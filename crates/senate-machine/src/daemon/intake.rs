use serde::Deserialize;

use super::*;
use crate::conference_floor::{ADDRESSED_META, Addressed, AddressedFloor};

fn adjourned_delegate(event: &Event, agent: &SenatorName) -> bool {
    if event.from != Address::Speaker
        || event.kind != Kind::Note
        || event
            .meta
            .get(meta::CONFERENCE_STATE)
            .and_then(|v| v.as_str())
            != Some("adjourned")
    {
        return false;
    }
    let Some(value) = event.meta.get(meta::CONFERENCE_REPORT) else {
        return false;
    };
    let Ok(report) = senate_core::ConferenceReportPayload::deserialize(value) else {
        return false;
    };
    let recipient = Address::senator(agent);
    event.committee == report.conference_id.as_committee_id()
        && event.to.contains(&recipient)
        && report.convener != recipient
        && report.ephemeral_delegates.contains(&recipient)
}

fn conference_invite_banner(
    event: &Event,
    fallback: Option<&str>,
    locale: Locale,
) -> Option<String> {
    let value = event.meta.get(meta::CONFERENCE_INVITE)?;
    let invite = senate_core::ConferenceInvitePayload::deserialize(value).ok()?;
    if event.from != Address::Speaker || invite.target.as_ref()?.address() != &Address::Chair {
        return None;
    }
    let profile = invite.profile.as_deref().or(fallback).map_or_else(
        || {
            locale
                .pick("本机 [conference].profile", "local [conference].profile")
                .to_owned()
        },
        |profile| format!("`{profile}`"),
    );
    Some(locale.pick(
        format!("如获授权派代表，请在主席项目的同一 cwd 中用 {profile} 启动专用会话，然后通过 rsvp（response=delegate、senator=新会话、ephemeral=true）提供简短委托说明。休会时会自动停止该代表会话。"),
        format!("If authorized to delegate, spawn a dedicated session in the chair’s project cwd using {profile}. RSVP with response=delegate, senator set to the new session, ephemeral=true, and a concise brief. Adjournment stops the delegate session."),
    ))
}

fn conference_target(event: &Event, agent: &SenatorName) -> bool {
    let recipient = Address::senator(agent).to_string();
    event
        .meta
        .get(senate_core::conference::PUSH_TARGETS)
        .and_then(serde_json::Value::as_array)
        .is_some_and(|targets| {
            targets
                .iter()
                .any(|target| target.as_str() == Some(&recipient))
        })
}

async fn workspace_hints(cwd: &std::path::Path) -> (Option<String>, Option<String>) {
    let dir = cwd
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    (dir, crate::checkpoint::branch(cwd).await)
}

impl Shared {
    // ---- log epochs and resyncs -------------------------------------------

    pub(crate) fn resyncs(&self) -> watch::Receiver<u64> {
        self.resyncs.subscribe()
    }

    /// Compare an epoch the server named with the recorded one. The first
    /// epoch seen is recorded, unless cursors from another server are on
    /// file (then it counts as a change). `None` (a server from before
    /// epochs) tells nothing.
    fn epoch_check(&self, observed: Option<&str>) -> Result<EpochCheck, StoreError> {
        let Some(observed) = observed.filter(|e| !e.is_empty()) else {
            return Ok(EpochCheck::Same);
        };
        let server = self.api.base_url();
        match self.store.epoch(server)? {
            Some(known) if known == observed => Ok(EpochCheck::Same),
            Some(_) => Ok(EpochCheck::Changed(observed.to_string())),
            None if self.store.has_other_epochs(server)? => {
                Ok(EpochCheck::Changed(observed.to_string()))
            }
            None => {
                self.store.set_epoch(server, observed)?;
                tracing::info!(epoch = observed, "recorded the server's log epoch");
                Ok(EpochCheck::Same)
            }
        }
    }

    /// For intake: a changed epoch stops it.
    pub(crate) fn check_epoch(&self, observed: Option<&str>) -> Result<(), Intake> {
        match self.epoch_check(observed)? {
            EpochCheck::Same => Ok(()),
            EpochCheck::Changed(new) => Err(Intake::Resync(Resync::Epoch(new))),
        }
    }

    /// For everything else: resync now when the epoch changed.
    pub(super) async fn note_epoch(&self, observed: Option<&str>) {
        match self.epoch_check(observed) {
            Ok(EpochCheck::Same) => {}
            Ok(EpochCheck::Changed(new)) => self.resync_epoch(&new).await,
            Err(e) => tracing::warn!("reading the recorded log epoch: {e}"),
        }
    }

    /// What an API error means for intake: a new epoch or `cursor_ahead`
    /// is a resync, anything else a lost connection.
    pub(crate) fn api_failure(&self, e: ApiClientError) -> Intake {
        if let Err(stop) = self.check_epoch(e.epoch()) {
            return stop;
        }
        if e.is_cursor_ahead() {
            Intake::Resync(Resync::CursorAhead)
        } else {
            Intake::Failed(e.into())
        }
    }

    /// Hold off resyncs while intake writes; `Moved` when one happened
    /// since `generation`.
    pub(super) async fn intake_guard(
        &self,
        generation: u64,
    ) -> Result<RwLockReadGuard<'_, u64>, Intake> {
        let guard = self.generation.read().await;
        if *guard == generation {
            Ok(guard)
        } else {
            Err(Intake::Resync(Resync::Moved))
        }
    }

    /// Carry out what a stream worker found, `seen` being the generation
    /// its connection began in.
    pub(crate) async fn resync(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        resync: Resync,
        seen: u64,
    ) {
        match resync {
            Resync::Epoch(new) => self.resync_epoch(&new).await,
            Resync::CursorAhead => self.resync_committee(agent, committee, seen).await,
            Resync::Moved => {}
        }
    }

    /// The server's log was reset: drop every cursor and queue row, record
    /// the new epoch, and make every stream reconnect (and so re-seed).
    pub(super) async fn resync_epoch(&self, new: &str) {
        let mut generation = self.generation.write().await;
        let server = self.api.base_url();
        let old = match self.store.epoch(server) {
            Ok(old) => old,
            Err(e) => {
                tracing::warn!("reading the recorded log epoch: {e}");
                return;
            }
        };
        if old.as_deref() == Some(new) {
            return; // Another worker got here first.
        }
        match self.store.reset_for_epoch(server, new) {
            Ok(summary) => {
                lock(&self.escalations).clear();
                lock(&self.conference_subscriptions).clear();
                lock(&self.conference_floors).clear();
                lock(&self.triage_notes).clear();
                *generation += 1;
                self.resyncs.send_replace(*generation);
                for p in lock(&self.pushes).values_mut() {
                    p.failures = 0;
                    p.retry_at = None;
                }
                tracing::warn!(
                    old = old.as_deref().unwrap_or("(none recorded)"),
                    new,
                    committees = summary.committees,
                    dropped = summary.undelivered,
                    "the server's log was reset (its epoch changed): dropped every cursor and the \
                     undelivered items of the old log; each committee re-joins at its current head"
                );
            }
            Err(e) => tracing::warn!("resetting state for the new log epoch failed: {e}"),
        }
    }

    /// The server says `agent`'s cursor on `committee` is beyond its log:
    /// drop that agent's cursor and queue rows there so its stream re-seeds.
    /// Another agent's stream on the same committee finds the same and
    /// resets its own; until then its cursor is left alone, so a stream
    /// still connected never sees its cursor vanish under it.
    async fn resync_committee(&self, agent: &SenatorName, committee: &CommitteeId, seen: u64) {
        let generation = self.generation.write().await;
        if *generation != seen {
            return; // A full resync already happened since.
        }
        match self.store.reset_committee(agent, committee) {
            Ok(dropped) => tracing::warn!(
                %agent,
                %committee,
                dropped,
                "the server says this bridge's cursor is beyond the committee's log \
                 (cursor_ahead), so the log was reset: dropped the committee's cursor and its \
                 undelivered items; re-joining at the current head"
            ),
            Err(e) => tracing::warn!(%committee, "resetting the committee failed: {e}"),
        }
    }

    // ---- first join ------------------------------------------------------

    /// Give `agent` a cursor on `committee` if it has none (first join, or
    /// after a reset).
    pub(crate) async fn ensure_seeded(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        generation: u64,
    ) -> Result<(), Intake> {
        if self.store.has_cursor(agent, committee)? {
            return Ok(());
        }
        let (delivered, reported, from) = if senate_core::is_conference_stream(committee) {
            // The room may have already reached quorum before its first connection.
            (Seq::ZERO, Seq::ZERO, "the start of the conference")
        } else {
            self.seed_point(agent, committee, false).await?
        };
        let _guard = self.intake_guard(generation).await?;
        if self
            .store
            .seed_cursor(agent, committee, delivered, reported)?
        {
            tracing::info!(
                %agent,
                %committee,
                cursor = %delivered,
                "first join: starting after seq {delivered} ({from}); earlier events wait for \
                 catch_up"
            );
        }
        Ok(())
    }

    /// `(delivered, reported, why)` for an agent joining a committee for the
    /// first time.
    pub(super) async fn seed_point(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        restoring: bool,
    ) -> Result<(Seq, Seq, &'static str), Intake> {
        let server = self
            .api
            .read_cursor(committee, api::CURSOR_DELIVERED, Some(agent), restoring)
            .await
            .map_err(|e| self.api_failure(e))?;
        if server > Seq::ZERO {
            let before = Seq(server.0 - 1);
            if self.probe(committee, before).await? == Some(server) {
                return Ok((
                    server,
                    server,
                    "this agent's delivered cursor on the server",
                ));
            }
            tracing::warn!(
                %agent,
                %committee,
                cursor = %server,
                "this agent's delivered cursor on the server is beyond the log; ignoring it"
            );
        }
        Ok((
            self.head(committee).await?,
            Seq::ZERO,
            "the committee's head",
        ))
    }

    /// The seq of the first event after `after`, if any.
    pub(super) async fn probe(
        &self,
        committee: &CommitteeId,
        after: Seq,
    ) -> Result<Option<Seq>, Intake> {
        let page = self.page(committee, after, 1).await?;
        Ok(page.and_then(|p| p.events.first().and_then(client::seq_of)))
    }

    /// One page, epoch-checked; `None` when the server answers
    /// `cursor_ahead` (nothing after `after`).
    pub(super) async fn page(
        &self,
        committee: &CommitteeId,
        after: Seq,
        limit: usize,
    ) -> Result<Option<RawPage>, Intake> {
        self.checked_page(self.api.events(committee, after, Some(limit)).await)
    }

    fn checked_page(
        &self,
        page: Result<RawPage, ApiClientError>,
    ) -> Result<Option<RawPage>, Intake> {
        match page {
            Ok(page) => {
                self.check_epoch(page.epoch.as_deref())?;
                Ok(Some(page))
            }
            Err(e) if e.is_cursor_ahead() => {
                self.check_epoch(e.epoch())?;
                Ok(None)
            }
            Err(e) => Err(self.api_failure(e)),
        }
    }

    /// The committee's last seq: one full page for a short log, else a
    /// gallop and bisection with one-event probes.
    pub(super) async fn head(&self, committee: &CommitteeId) -> Result<Seq, Intake> {
        let Some(page) = self.page(committee, Seq::ZERO, api::MAX_PAGE).await? else {
            return Ok(Seq::ZERO);
        };
        let Some(mut lo) = page.events.iter().filter_map(client::seq_of).max() else {
            return Ok(Seq::ZERO);
        };
        if !page.has_more {
            return Ok(lo);
        }
        // `lo` holds an event; nothing comes after `hi`.
        let mut probes = 0;
        let mut step = lo.0.max(1);
        let mut hi = loop {
            let at = Seq(lo.0.saturating_add(step));
            probes += 1;
            match self.probe(committee, at).await? {
                Some(s) if probes < HEAD_PROBES => {
                    lo = s;
                    step = step.saturating_mul(2);
                }
                Some(s) => return Ok(s),
                None => break at,
            }
        };
        while hi > lo && probes < HEAD_PROBES {
            let mid = Seq(lo.0 + (hi.0 - lo.0) / 2);
            probes += 1;
            match self.probe(committee, mid).await? {
                Some(s) => lo = s,
                None => hi = mid,
            }
        }
        Ok(lo)
    }

    // ---- intake (called by stream workers) -------------------------------

    /// Take in one event from `agent`'s stream on `committee`: fill any gap
    /// before it from the events API, then record it (and enqueue it for
    /// the agent when directed to it). An undecodable event only moves the
    /// cursor past it.
    pub(crate) async fn take_in(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        incoming: Incoming,
        generation: u64,
        dirty: &Notify,
    ) -> Result<(), Intake> {
        let _guard = self.intake_guard(generation).await?;
        if let Incoming::Event(e) = &incoming
            && &e.committee != committee
        {
            tracing::warn!(%agent, %committee, other = %e.committee, "stream carried another committee's event; ignored");
            return Ok(());
        }
        let seq = incoming.seq();
        let cursor = self.store.delivered_cursor(agent, committee)?;
        if seq <= cursor {
            return Ok(());
        }
        if seq > cursor.next() {
            tracing::info!(%agent, %committee, after = %cursor, next = %seq, "gap in stream; reading it from the log");
            self.fill_gap(agent, committee, cursor, seq, dirty).await?;
        }
        match incoming {
            Incoming::Event(e) => self.ingest_one(agent, &e, dirty).await?,
            Incoming::Undecodable { seq, error } => {
                self.skip_undecodable(agent, committee, seq, &error, dirty)?;
            }
        }
        Ok(())
    }

    async fn fill_gap(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        mut after: Seq,
        until: Seq,
        dirty: &Notify,
    ) -> Result<(), Intake> {
        loop {
            let page = if let Ok(id) = committee.as_str().parse::<senate_core::ConferenceId>() {
                self.checked_page(
                    self.api
                        .conference_events(&id, after, api::MAX_PAGE, agent)
                        .await,
                )?
            } else {
                self.page(committee, after, api::MAX_PAGE).await?
            };
            let Some(page) = page else {
                // Our cursor is beyond the log, yet the stream sent `until`.
                return Err(Intake::Resync(Resync::CursorAhead));
            };
            let mut progressed = false;
            for value in page.events {
                let decoded = client::decode_event(value);
                let Some(seq) = decoded.seq() else {
                    tracing::warn!(%committee, after = %after, "skipped an event with no readable seq in a page");
                    continue;
                };
                if seq >= until {
                    return Ok(());
                }
                if seq <= after {
                    continue;
                }
                after = seq;
                progressed = true;
                match decoded {
                    Decoded::Event(e) if &e.committee == committee => {
                        self.ingest_one(agent, &e, dirty).await?;
                    }
                    Decoded::Event(e) => {
                        let error = format!("it belongs to committee {}", e.committee);
                        self.skip_undecodable(agent, committee, seq, &error, dirty)?;
                    }
                    Decoded::Undecodable { error, .. } => {
                        self.skip_undecodable(agent, committee, seq, &error, dirty)?;
                    }
                }
            }
            if !page.has_more || !progressed {
                return Ok(());
            }
        }
    }

    /// Fold the room event `event` into `agent`'s addressed floor
    /// ([`crate::conference_floor`]): the floor after it, and the
    /// notification it gives `agent`, if any. Intake reads every room event
    /// in order, so a kept floor is current; one that is missing (a
    /// restart) is rebuilt from the room log before `event`, so the answer
    /// never depends on this daemon's past. A room this agent cannot read
    /// gives no floor and no notification. The caller keeps the floor once
    /// the event is ingested.
    async fn fold_addressed(
        &self,
        agent: &SenatorName,
        event: &Event,
    ) -> Result<(Option<AddressedFloor>, Option<Addressed>), Intake> {
        let key = (agent.clone(), event.committee.clone());
        let cached = lock(&self.conference_floors).get(&key).cloned();
        let floor = match cached {
            Some(floor) => Some(floor),
            // A lifecycle note notifies no one: the next post rebuilds.
            None if crate::conference_floor::lifecycle(event) => None,
            None => {
                self.rebuild_floor(agent, &event.committee, event.seq)
                    .await?
            }
        };
        let Some(mut floor) = floor else {
            return Ok((None, None));
        };
        let addressed = floor
            .observe(event, &self.people())
            .into_iter()
            .find_map(|(to, addressed)| (&to == agent).then_some(addressed));
        Ok((Some(floor), addressed))
    }

    /// `agent`'s addressed floor of `room` folded over its events before
    /// `until`, read as `agent` reads the room; `None` when the server
    /// refuses `agent` the room.
    async fn rebuild_floor(
        &self,
        agent: &SenatorName,
        room: &CommitteeId,
        until: Seq,
    ) -> Result<Option<AddressedFloor>, Intake> {
        let mut floor = AddressedFloor::default();
        let Ok(id) = room.as_str().parse::<senate_core::ConferenceId>() else {
            return Ok(None);
        };
        let people = self.people();
        let mut after = Seq::ZERO;
        while after.next() < until {
            let page = match self
                .api
                .conference_events(&id, after, api::MAX_PAGE, agent)
                .await
            {
                Err(e) if matches!(e.status(), Some(403 | 404)) => {
                    tracing::info!(%agent, %room, "cannot read the room for its addressed floor: {e}");
                    return Ok(None);
                }
                page => self.checked_page(page)?,
            };
            let Some(page) = page else {
                break;
            };
            let mut progressed = false;
            for value in page.events {
                let decoded = client::decode_event(value);
                let Some(seq) = decoded.seq().filter(|seq| *seq > after) else {
                    continue;
                };
                if seq >= until {
                    return Ok(Some(floor));
                }
                after = seq;
                progressed = true;
                if let Decoded::Event(e) = decoded {
                    floor.observe(&e, &people);
                }
            }
            if !page.has_more || !progressed {
                break;
            }
        }
        Ok(Some(floor))
    }

    /// Move the cursor past an event this build cannot read, so it is never
    /// fetched again.
    fn skip_undecodable(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        seq: Seq,
        error: &str,
        dirty: &Notify,
    ) -> Result<(), StoreError> {
        if self.store.advance(agent, committee, seq)? {
            tracing::warn!(%agent, %committee, %seq, "skipped event seq {seq}: this bridge cannot decode it ({error})");
            dirty.notify_one();
        }
        Ok(())
    }

    /// Seed which agents' work on `committee` is `agent`'s from the
    /// server's presence (a stream opened). Best effort: a failure keeps
    /// what the stream folded so far.
    pub(crate) async fn seed_covering(&self, agent: &SenatorName, committee: &CommitteeId) {
        match self.api.presence(committee).await {
            Ok(page) => {
                lock(&self.covering).seed(agent, committee, &page.agents);
                let mut duties = lock(&self.duties);
                duties.retain(|(c, _), _| c != committee);
                // The page's own duties, else what each presence carries
                // (an older server).
                let listed = page.duties.iter().map(|(a, d)| (a.clone(), d.clone()));
                let carried = page
                    .agents
                    .iter()
                    .filter_map(|p| Some((p.agent.clone(), p.duty.clone()?)));
                for (agent, duty) in listed.chain(carried) {
                    if !duty.is_empty() {
                        duties.entry((committee.clone(), agent)).or_insert(duty);
                    }
                }
            }
            Err(e) => tracing::debug!(%committee, "presence unavailable for reassigned work: {e}"),
        }
    }

    async fn ingest_one(
        &self,
        agent: &SenatorName,
        event: &Event,
        dirty: &Notify,
    ) -> Result<(), Intake> {
        // Raw external chat is for the built-in Speaker policy alone. In
        // particular, an alternate desk worker must not receive it directly.
        if event.is_bot_chat() {
            if self.store.advance(agent, &event.committee, event.seq)? {
                dirty.notify_one();
            }
            return Ok(());
        }
        if senate_core::is_conference_stream(&event.committee) {
            // Only this daemon marks an addressed notification.
            let mut event = event.clone();
            event.meta.remove(ADDRESSED_META);
            let (floor, addressed) = self.fold_addressed(agent, &event).await?;
            let event = &mut event;
            let state = event.meta.get(meta::CONFERENCE_STATE).cloned();
            let state = state.as_ref();
            let adjourned = state.and_then(|v| v.as_str()) == Some("adjourned");
            if adjourned {
                self.store
                    .cancel_conference_history(agent, &event.committee, event.seq)?;
            }
            let delegate = adjourned_delegate(event, agent);
            let stopped = if delegate {
                self.stop_conference_delegate(agent, event)
                    .await
                    .map_err(|err| {
                        Intake::Failed(anyhow::anyhow!(
                            "stopping conference delegate {agent}: {err}"
                        ))
                    })?
            } else {
                false
            };
            let recipient = Address::senator(agent);
            // Older posts did not store the floor decision. Only historical
            // lifecycle notes have reliable delivery targets. A post the
            // floor gave no turn still reaches an agent its `to` names,
            // within Senate's bound ([`crate::conference_floor`]).
            let (directed, ingested) = {
                // Serialize the decision and queue write with subscription updates.
                let rooms = lock(&self.conference_subscriptions);
                let current = Self::conference_replay_end(&rooms, agent, &event.committee)
                    .flatten()
                    .is_none_or(|end| event.seq == end);
                let turn = state.is_none() && conference_target(event, agent);
                let addressed = addressed.filter(|_| state.is_none() && !turn);
                let directed = current
                    && !stopped
                    && event.from != recipient
                    && if state.is_some() {
                        event.to.contains(&recipient)
                    } else {
                        turn || addressed.is_some()
                    };
                if directed && let Some(addressed) = addressed {
                    event
                        .meta
                        .insert(ADDRESSED_META.into(), serde_json::json!(addressed));
                }
                (directed, self.store.ingest(agent, event, directed, None)?)
            };
            {
                let mut floors = lock(&self.conference_floors);
                let key = (agent.clone(), event.committee.clone());
                match floor {
                    Some(floor) if !adjourned => {
                        floors.insert(key, floor);
                    }
                    _ => {
                        floors.remove(&key);
                    }
                }
            }
            if ingested.is_some() {
                if directed {
                    self.work.notify_one();
                }
                if adjourned {
                    self.committees_changed.notify_one();
                }
                if state.is_some() {
                    self.publish(WatchEvent::ConferencesChanged);
                }
            }
            return Ok(());
        }
        if let Some(cached) = lock(&self.escalations).get_mut(&event.committee)
            && event.seq > cached.head
        {
            cached.expired = true;
        }
        self.activity.publish(event, true);
        self.order_runs_dispatched(event);
        if self.observe_chair(event) {
            self.seed_chair(&event.committee).await;
        }
        // Only the daemon marks a queued item as one to cover.
        let planted;
        let event = if event.meta.contains_key(format::COVER_META)
            || event.meta.contains_key(format::COVER_NOTES_META)
        {
            let mut clean = event.clone();
            clean.meta.remove(format::COVER_META);
            clean.meta.remove(format::COVER_NOTES_META);
            planted = clean;
            &planted
        } else {
            event
        };
        self.note_cover_change(agent, event);
        if let Some(duty) = senate_core::DutyPayload::of(event) {
            let seat = (event.committee.clone(), duty.senator);
            let mut duties = lock(&self.duties);
            if duty.duty.is_empty() {
                duties.remove(&seat);
            } else {
                duties.insert(seat, duty.duty);
            }
        }
        let directed = {
            let mut covering = lock(&self.covering);
            covering.observe(event, agent);
            routing::should_push_covering(event, agent, &covering)
        } || self.for_speaker(agent, event)
            || self.for_chair(agent, event)
            || self.personal_revocation_for(agent, event).await?
            || self.answered_in_my_name(agent, event);
        // The default receives a single copy through office, including when
        // it happens to have a stream on the origin too.
        let directed = directed
            && !(event.committee.as_str() != default_secretary::COMMITTEE
                && format::secretary_summon_recipient(event, agent))
            && !(event.meta.contains_key(meta::CONFERENCE_REPORT)
                && conference_target(event, agent))
            // Bookkeeping changes nobody's next action: it stays in the
            // log and `catch_up`, and wakes nobody.
            && super::delivery::classify(event, &self.people())
                != super::delivery::DeliveryClass::Bookkeeping;
        let cap = if directed {
            self.unbound_cap(agent, &event.committee)?
        } else {
            None
        };
        if let Some(dropped) = self.store.ingest(agent, event, directed, cap)? {
            self.note_capped(agent, &event.committee, dropped);
            dirty.notify_one();
            self.note_thread_root_before(event);
            self.announce_to_person(event).await;
            self.note_thread_root_after(event);
            if matches!(
                event.kind,
                Kind::Question | Kind::Request | Kind::Answer | Kind::Status | Kind::Note
            ) {
                self.publish(WatchEvent::Inbox {
                    agent: agent.clone(),
                    committee: event.committee.clone(),
                    seq: event.seq,
                    kind: event.kind.clone(),
                });
            }
            if self.observe_task(agent, event)? {
                self.work.notify_one();
            }
            if directed {
                tracing::debug!(%agent, committee = %event.committee, seq = %event.seq, "directed event queued");
                self.work.notify_one();
            } else if event.is_directed_to(&Address::senator(agent))
                && routing::names_unknown_address(event)
            {
                tracing::warn!(
                    %agent,
                    committee = %event.committee,
                    seq = %event.seq,
                    "event names an address this bridge does not know; not pushed (catch_up shows it)"
                );
            }
        }
        Ok(())
    }

    fn note_thread_root_before(&self, event: &Event) {
        if event.thread.is_some() {
            return;
        }
        let mut roots = lock(&self.thread_roots);
        roots.insert(
            (event.committee.clone(), event.seq),
            senate_core::CommissionRoot::from_event(event),
        );
        while roots.len() > ANNOUNCED_CAP {
            roots.pop_first();
        }
    }

    fn note_thread_root_after(&self, event: &Event) {
        let Some(root_seq) = event.thread else {
            return;
        };
        let mut roots = lock(&self.thread_roots);
        let Some(root) = roots.get_mut(&(event.committee.clone(), root_seq)) else {
            return;
        };
        match event.kind {
            Kind::Answer if !senate_core::is_provisional(event) => {
                root.answered = true;
            }
            Kind::Question | Kind::Request | Kind::Note | Kind::Chat
                if event.from != Address::Speaker =>
            {
                root.answered = false;
            }
            _ => {}
        }
    }

    async fn commission_root_for(
        &self,
        committee: &CommitteeId,
        root_seq: Seq,
    ) -> Option<senate_core::CommissionRoot> {
        if let Some(cached) = lock(&self.thread_roots)
            .get(&(committee.clone(), root_seq))
            .cloned()
        {
            return Some(cached);
        }
        let fetched = tokio::time::timeout(
            Duration::from_millis(500),
            self.fetch_event(committee, root_seq),
        )
        .await
        .ok()?
        .ok()?;
        let parsed = senate_core::CommissionRoot::from_event(&fetched);
        let mut roots = lock(&self.thread_roots);
        roots.insert((committee.clone(), root_seq), parsed.clone());
        while roots.len() > ANNOUNCED_CAP {
            roots.pop_first();
        }
        Some(parsed)
    }

    /// Tell the person what is addressed to them or signals a sponsored task's
    /// blocker/completion: `watch` clients get a `for_person` line and, with no
    /// client showing notifications itself, the desktop gets one notification
    /// deduplicated across origin and destination threads.
    async fn announce_to_person(&self, event: &Event) {
        let direct = senate_core::attention(event, &self.config.person)
            .or_else(|| self.role_attention(event));
        let is_commission_candidate = event.thread.is_some()
            && ((event.kind == Kind::Answer && !senate_core::is_provisional(event))
                || (event.kind == Kind::Status
                    && StatusPayload::of(event)
                        .is_some_and(|s| s.state == StatusState::Suspended)));
        let root = if let Some(root_seq) = event.thread.filter(|_| is_commission_candidate) {
            self.commission_root_for(&event.committee, root_seq).await
        } else {
            None
        };
        let commission = root.as_ref().and_then(|r| {
            senate_core::commission_signal(event, r, &self.config.person, r.answered)
        });

        let (escalated, text, signal) = if let Some(sig) = commission {
            {
                let mut comm_seen = lock(&self.announced_commissions);
                if !comm_seen.insert((
                    sig.origin_committee.clone(),
                    sig.origin_root,
                    sig.kind,
                    sig.discriminator.clone(),
                )) {
                    return;
                }
                while comm_seen.len() > ANNOUNCED_CAP {
                    comm_seen.pop_first();
                }
            }
            {
                let mut seen = lock(&self.announced_to_person);
                seen.insert((event.committee.clone(), event.seq));
                while seen.len() > ANNOUNCED_CAP {
                    seen.pop_first();
                }
            }
            let escalated = sig.kind == senate_core::CommissionSignalKind::Blocked
                || direct.as_ref().is_some_and(|a| a.escalated);
            let text = if !sig.text.trim().is_empty() {
                sig.text
            } else {
                direct.map(|a| a.text).unwrap_or_default()
            };
            (escalated, text, Some(sig.kind))
        } else if let Some(attention) = direct {
            if event.kind == Kind::Answer && !senate_core::is_provisional(event) {
                if let Some(relayed_id) = event
                    .meta
                    .get(meta::RELAYED_EVENT_ID)
                    .and_then(|v| v.as_str())
                {
                    let mut comm_seen = lock(&self.announced_commissions);
                    if !comm_seen.insert((
                        event.committee.clone(),
                        event.thread.unwrap_or(event.seq),
                        senate_core::CommissionSignalKind::Completed,
                        relayed_id.to_owned(),
                    )) {
                        return;
                    }
                    while comm_seen.len() > ANNOUNCED_CAP {
                        comm_seen.pop_first();
                    }
                } else if let Some(origin) = root.as_ref().and_then(|r| r.origin.as_ref())
                    && let Some(oc) = origin.locator.committee()
                {
                    let mut comm_seen = lock(&self.announced_commissions);
                    comm_seen.insert((
                        oc.clone(),
                        origin.thread,
                        senate_core::CommissionSignalKind::Completed,
                        event.id.to_string(),
                    ));
                    while comm_seen.len() > ANNOUNCED_CAP {
                        comm_seen.pop_first();
                    }
                }
            }
            {
                let mut seen = lock(&self.announced_to_person);
                if !seen.insert((event.committee.clone(), event.seq)) {
                    return;
                }
                while seen.len() > ANNOUNCED_CAP {
                    seen.pop_first();
                }
            }
            (attention.escalated, attention.text, None)
        } else {
            return;
        };
        if let Some(notifications) = &self.notifications {
            // Named as the app names them: aliases as last read, else the
            // short form; never a bracketed id.
            let aliases = lock(&self.display_aliases).as_ref().map(|(_, a)| a.clone());
            let locale = self.locale;
            let line = crate::person::notification_line(
                &event.from,
                event.on_behalf_of.as_ref(),
                &event.kind,
                escalated,
                &text,
                locale,
                |m| crate::person::shown(m, Some(&event.committee), aliases.as_ref(), locale),
            );
            notifications.push(News {
                committee: event.committee.clone(),
                line,
            });
        }
        self.publish(WatchEvent::ForPerson {
            news: Box::new(event.clone()),
            escalated,
            text,
            signal,
        });
        if event.meta.contains_key(meta::CONFERENCE_INVITE)
            || event.meta.contains_key(meta::CONFERENCE_REPORT)
        {
            self.publish(WatchEvent::ConferencesChanged);
        }
    }

    /// Triage verdicts and takeovers off `agent`'s stream (see the module
    /// docs); each agent's stream cancels that agent's own waiting items.
    /// Returns whether the delivery plan may have changed.
    fn observe_task(&self, agent: &SenatorName, event: &Event) -> Result<bool, StoreError> {
        let mut changed = false;
        if event.from == Address::Speaker
            && let Some(triage) = TriagePayload::of(event)
        {
            let root = event.thread.unwrap_or(event.seq);
            self.store
                .record_verdict(&event.committee, root, triage.verdict)?;
            {
                let mut notes = lock(&self.triage_notes);
                notes.insert((event.committee.clone(), root), triage.clone());
                while notes.len() > ANNOUNCED_CAP {
                    notes.pop_first();
                }
            }
            if triage.verdict == TriageVerdict::NeedsHuman {
                let parked =
                    self.store
                        .cancel(Some(agent), &event.committee, root, false, "parked")?;
                if !parked.is_empty() {
                    tracing::info!(
                        %agent,
                        committee = %event.committee,
                        %root,
                        "the Speaker parked this on a person; not pushed"
                    );
                }
            }
            changed = true;
        }
        let change = if senate_core::ChairPayload::of(event).is_some()
            || senate_core::CommitteeSeatChange::of(event).is_some()
            || senate_core::CommitteeArchive::of(event).is_some()
        {
            Some(batch::GrantChange::Seats)
        } else if let (Some(parent), Some(status)) = (event.thread, StatusPayload::of(event))
            && (status.takeover.is_some()
                || matches!(status.state, StatusState::Suspended | StatusState::Archived))
        {
            Some(batch::GrantChange::Parent(parent))
        } else {
            if let Some(id) = event
                .meta
                .get(meta::DELEGATION_REVOKED)
                .and_then(|value| serde_json::from_value::<EventId>(value.clone()).ok())
            {
                self.revoke_personal_roots(&event.committee, &[id]);
            }
            None
        };
        if let Some(change) = change {
            // An outstanding claim schedules its own recheck if invalidated.
            // The next fresh lookup sees the change directly.
            let _ = lock(&self.seat_revocations).send((event.committee.clone(), change));
        }
        // A shared verdict can name several seats' grants. Only the
        // authoritative per-seat delivery check can refuse this copy.
        if let Some(revoke) = senate_core::SeatGrantRevocation::verified(event, &self.people()) {
            let _ = lock(&self.seat_revocations).send((
                event.committee.clone(),
                batch::GrantChange::Revoked(revoke.grant_id),
            ));
            if self.store.waiting_for(agent)?.iter().any(|item| {
                item.event.committee == event.committee
                    && self.is_non_own_person_seat_request(&item.event)
            }) {
                self.batch_recheck_due(Instant::now());
                changed = true;
            }
        }
        if let Some(revoke) = senate_core::BatchPlanRevocation::verified(event, &self.people()) {
            // A person ended a plan: its dispatches not yet pushed never are,
            // whatever verdict they had.
            for item in self.store.waiting_for(agent)? {
                if item.event.committee == event.committee
                    && senate_core::BatchDispatch::of(&item.event)
                        .is_some_and(|d| d.plan_id == revoke.plan_id)
                {
                    let cancelled = self.store.cancel(
                        Some(agent),
                        &item.event.committee,
                        item.event.seq,
                        true,
                        "plan revoked",
                    )?;
                    if !cancelled.is_empty() {
                        tracing::info!(
                            %agent,
                            committee = %event.committee,
                            root = %item.event.seq,
                            plan = %revoke.plan_id,
                            "a person revoked the batch plan; its dispatch is not pushed"
                        );
                    }
                }
            }
            changed = true;
        }
        if let Some(root) = event.thread
            && (answered_for_me_in_takeover(event, agent)
                || answered_for_me_by_a_secretary(event, agent, &self.companion_config.name))
        {
            // The answer a secretary gave in the agent's name is itself
            // pushed to it when it returns: only the question it answers
            // is cancelled then, not the whole thread.
            let whole_thread = !self.answered_in_my_name(agent, event);
            let answered = self.store.cancel(
                Some(agent),
                &event.committee,
                root,
                whole_thread,
                "answered",
            )?;
            if !answered.is_empty() {
                tracing::info!(
                    committee = %event.committee,
                    %root,
                    count = answered.len(),
                    "the Speaker answered this for me while I was away; not pushed (the hand-back note lists it)"
                );
            }
            changed = true;
        }
        if let (Some(root), Some(status)) = (event.thread, StatusPayload::of(event))
            && let Some(who) = &status.takeover
        {
            let cancelled =
                self.store
                    .cancel(Some(agent), &event.committee, root, true, "takeover")?;
            if !cancelled.is_empty() {
                tracing::info!(
                    committee = %event.committee,
                    %root,
                    %who,
                    count = cancelled.len(),
                    "a person took the thread over; its waiting items are cancelled"
                );
            }
            changed = true;
        }
        Ok(changed)
    }

    /// Where `item` goes now, among `cands`, its agent's sessions (see the
    /// module docs).
    pub(super) fn route<'a>(
        &self,
        item: &QueueItem,
        cands: &[&'a Session],
    ) -> Result<Route<'a>, StoreError> {
        let event = &item.event;
        let target = self.recipient(&item.agent, event, cands)?;
        // A batch dispatch goes only on a grant: the Speaker's scope check
        // (or a person's own say). Never on a timeout: it waits unrouted, so
        // nothing behind it waits with it. Where nothing triages no grant
        // will come, and a refusal or any other verdict parks it.
        if senate_core::is_dispatch(event) && event.thread.is_none() {
            let verdict = self.store.verdict(&event.committee, event.seq)?;
            match verdict {
                Some(TriageVerdict::Agent) => {}
                None if self.triaged.load(Ordering::Relaxed) => {
                    return Ok(Route::Wait {
                        until: Instant::now() + self.timing.triage_wait,
                        to: None,
                    });
                }
                None => {
                    let max_wait = self.timing.triage_wait.min(Duration::from_secs(2));
                    let waited = (chrono::Utc::now() - item.enqueued_at)
                        .to_std()
                        .unwrap_or_default();
                    if waited < max_wait {
                        return Ok(Route::Wait {
                            until: Instant::now() + (max_wait - waited),
                            to: None,
                        });
                    }
                    self.store.cancel(
                        Some(&item.agent),
                        &event.committee,
                        event.seq,
                        false,
                        "no scope check",
                    )?;
                    tracing::info!(
                        committee = %event.committee,
                        seq = %event.seq,
                        why = "no scope check",
                        "batch dispatch without a grant; not pushed"
                    );
                    return Ok(Route::Nowhere);
                }
                Some(_) => {
                    self.store.cancel(
                        Some(&item.agent),
                        &event.committee,
                        event.seq,
                        false,
                        "parked",
                    )?;
                    tracing::info!(
                        committee = %event.committee,
                        seq = %event.seq,
                        why = "parked",
                        "batch dispatch without a grant; not pushed"
                    );
                    return Ok(Route::Nowhere);
                }
            }
        }
        // A question covered for an away principal is not triaged: the
        // principal's own copy is, when it returns.
        let people = self.people();
        let seat_request = self.is_non_own_person_seat_request(event);
        if (needs_triage(event, &people) || seat_request)
            && format::cover_principal(event).is_none()
        {
            match self.store.verdict(&event.committee, event.seq)? {
                Some(TriageVerdict::NeedsHuman) => {
                    self.store.cancel(
                        Some(&item.agent),
                        &event.committee,
                        event.seq,
                        false,
                        "parked",
                    )?;
                    return Ok(Route::Nowhere);
                }
                Some(_) => {}
                None if self.is_own_person_direct(event) => {}
                None if seat_request => {
                    let max_wait = if self.triaged.load(Ordering::Relaxed) {
                        self.timing.triage_wait
                    } else {
                        self.timing.triage_wait.min(Duration::from_millis(250))
                    };
                    let waited = (chrono::Utc::now() - item.enqueued_at)
                        .to_std()
                        .unwrap_or_default();
                    if waited < max_wait {
                        return Ok(Route::Wait {
                            until: Instant::now() + (max_wait - waited),
                            to: target,
                        });
                    }
                    // A missing verdict never authorizes execution.
                    self.store.cancel(
                        Some(&item.agent),
                        &event.committee,
                        event.seq,
                        false,
                        "unverified_request",
                    )?;
                    return Ok(Route::Nowhere);
                }
                None if self.triaged.load(Ordering::Relaxed) && needs_triage(event, &people) => {
                    let waited = (chrono::Utc::now() - item.enqueued_at)
                        .to_std()
                        .unwrap_or_default();
                    if waited < self.timing.triage_wait {
                        return Ok(Route::Wait {
                            until: Instant::now() + (self.timing.triage_wait - waited),
                            to: target,
                        });
                    }
                }
                None => {}
            }
        }
        // A person is talking with the recipient: what can wait, waits
        // (see `delivery`'s module docs). Held unrouted (`to: None`), so
        // the session's urgent items still go and no session holds it.
        if let Some(session) = target
            && let Some(wait) = self.held_for_dialogue(item, session)?
        {
            return Ok(Route::Wait {
                until: Instant::now() + wait,
                to: None,
            });
        }
        Ok(target.map_or(Route::Nowhere, Route::To))
    }

    /// The session of `agent` that `event` goes to: its thread's owner
    /// while that is a live session of this agent, else the usual choice
    /// ([`routing::choose`]).
    pub(super) fn recipient<'a>(
        &self,
        agent: &SenatorName,
        event: &Event,
        cands: &[&'a Session],
    ) -> Result<Option<&'a Session>, StoreError> {
        if let Some(root) = event.thread
            && let Some(owner) = self.store.owner(&event.committee, root)?
            && &owner.agent == agent
            && let Some(session) = cands.iter().find(|s| s.session_id == owner.session)
        {
            return Ok(Some(session));
        }
        Ok(routing::choose(event, cands, routing::cwd_contains))
    }

    /// Strip untrusted enrichment before local preparation. Keep the desk
    /// routing mark intact until the last authorization check.
    pub(super) fn clear_delivery_notes(item: &mut QueueItem) {
        let event = &mut item.event;
        event.meta.remove(format::LEDGER_HINT_META);
        // The daemon's own mark on a question queued for a secretary to
        // cover stands; on anything addressed to the agent itself it is
        // not ours.
        if event.is_directed_to(&Address::senator(&item.agent)) {
            event.meta.remove(format::COVER_META);
        }
        event.meta.remove(format::COVER_NOTES_META);
    }

    /// The event as pushed to `agent`: for reassigned work it says whose
    /// message it was; a root that went through triage carries the verdict
    /// in `meta.triage`, so its header can say so (`unsure` when none came
    /// in time).
    pub(super) fn annotate(&self, agent: &SenatorName, mut event: Event) -> Event {
        if senate_core::is_conference_stream(&event.committee) {
            event.meta.retain(|key, _| {
                matches!(
                    key.as_str(),
                    meta::CONFERENCE_ID
                        | meta::CONFERENCE_STATE
                        | meta::CONFERENCE_REPORT
                        | ADDRESSED_META
                )
            });
            return event;
        }
        if let Some(banner) = conference_invite_banner(
            &event,
            self.config.conference.profile.as_deref(),
            self.locale,
        ) {
            event.body.push_str("\n\n");
            event.body.push_str(&banner);
        }
        event.meta.remove(format::COVERING_META);
        event.meta.remove(format::SPEAKER_META);
        event.meta.remove(format::CHAIR_META);
        if !event.is_directed_to(&Address::senator(agent)) && self.for_chair(agent, &event) {
            event.meta.insert(
                format::CHAIR_META.into(),
                event.committee.to_string().into(),
            );
        }
        if !event.is_directed_to(&Address::senator(agent)) && self.for_speaker(agent, &event) {
            let senate = self
                .senate_path()
                .map(|p| p.to_string())
                .unwrap_or_default();
            event
                .meta
                .insert(format::SPEAKER_META.into(), senate.into());
        }
        if !event.is_directed_to(&Address::senator(agent))
            && let Some(old) = lock(&self.covering).covered_for(&event, agent)
        {
            event
                .meta
                .insert(format::COVERING_META.into(), old.to_string().into());
        }
        // Where nothing triages, no verdict is not "the Speaker was too slow";
        // an explicit deterministic verdict from the server still stands.
        if needs_triage(&event, &self.people()) && format::cover_principal(&event).is_none() {
            let verdict = self
                .store
                .verdict(&event.committee, event.seq)
                .ok()
                .flatten();
            if verdict.is_some() || self.triaged.load(Ordering::Relaxed) {
                let cached = lock(&self.triage_notes)
                    .get(&(event.committee.clone(), event.seq))
                    .cloned();
                let triage = match (verdict, cached) {
                    (Some(v), Some(mut note)) if note.verdict == v => {
                        note.verdict = v;
                        note
                    }
                    (Some(v), _) => TriagePayload {
                        seat_grants: None,
                        verdict: v,
                        p_needs_human: 0.0,
                        p_agent: 0.0,
                        p_unsure: 0.0,
                        rule: None,
                        reason: None,
                    },
                    (None, _) => TriagePayload {
                        seat_grants: None,
                        verdict: TriageVerdict::Unsure,
                        p_needs_human: 0.0,
                        p_agent: 0.0,
                        p_unsure: 0.0,
                        rule: None,
                        reason: Some("the Speaker gave no verdict in time".into()),
                    },
                };
                event.meta.insert(meta::TRIAGE.into(), triage.value());
            }
        }
        event
    }

    /// The session, as `agent`, now owns the threads of the roots it was
    /// pushed.
    pub(super) fn own_roots(
        &self,
        agent: &SenatorName,
        events: &[Event],
        sid: &str,
    ) -> Result<(), StoreError> {
        let owner = TaskOwner {
            agent: agent.clone(),
            session: sid.to_string(),
        };
        for e in events.iter().filter(|e| e.thread.is_none()) {
            self.store.set_owner(&e.committee, e.seq, &owner)?;
        }
        Ok(())
    }

    /// The pending cap for an item of `agent` on `committee` taken in now:
    /// [`PENDING_CAP`] with no live session of the agent bound there, none
    /// otherwise. The store applies it in the intake's own transaction.
    pub(crate) fn unbound_cap(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<Option<usize>, StoreError> {
        let bound = self
            .store
            .live_sessions()?
            .iter()
            .any(|s| &s.agent == agent && s.committee() == Some(committee));
        Ok((!bound).then_some(PENDING_CAP))
    }

    /// Log what the cap dropped at an intake.
    pub(crate) fn note_capped(&self, agent: &SenatorName, committee: &CommitteeId, dropped: usize) {
        if dropped > 0 {
            tracing::warn!(
                %agent,
                %committee,
                dropped,
                "no session is bound; dropped the oldest waiting items (keeping {PENDING_CAP}); \
                 the next push says so"
            );
        }
    }

    /// `PUT` `agent`'s `delivered` cursor on `committee` when it moved.
    pub(crate) async fn report_cursor(&self, agent: &SenatorName, committee: &CommitteeId) {
        let row = match self.store.cursor(agent, committee) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(%agent, %committee, "reading cursor: {e}");
                return;
            }
        };
        if row.delivered <= row.reported {
            return;
        }
        match self
            .api
            .put_cursor(committee, api::CURSOR_DELIVERED, Some(agent), row.delivered)
            .await
        {
            Ok(_) => {
                if let Err(e) = self.store.mark_reported(agent, committee, row.delivered) {
                    tracing::warn!(%agent, %committee, "recording cursor report: {e}");
                }
            }
            Err(e) => tracing::debug!(%agent, %committee, "cursor report failed: {e}"),
        }
    }

    /// `agent`'s heartbeat on `committee`: its own live sessions there and
    /// its own delivered cursor.
    pub(crate) async fn heartbeat(&self, agent: &SenatorName, committee: &CommitteeId) {
        // Its own sessions only. Every stream of every agent beats once a
        // minute, and each beat used to check every live session of every
        // agent to count its own: streams times sessions. The sweep still
        // checks them all.
        let (sessions, cursor) = match (
            self.checked_live_sessions_of(Some(agent)),
            self.store.delivered_cursor(agent, committee),
        ) {
            (Ok(s), Ok(c)) => (
                s.into_iter()
                    .filter(|s| &s.agent == agent && s.committee() == Some(committee))
                    .collect::<Vec<_>>(),
                c,
            ),
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(%agent, %committee, "reading state for heartbeat: {e}");
                return;
            }
        };
        // A seat can have multiple sessions. Use both hints from the most
        // recently active one, even if HEAD has changed since registration.
        let (dir, branch) = match sessions.iter().max_by_key(|s| s.last_seen) {
            Some(session) => workspace_hints(&session.cwd).await,
            None => (None, None),
        };
        let on_demand = sessions.is_empty()
            && self.store.paused(agent).ok().flatten().is_some_and(|p| {
                &p.committee == committee
                    && p.is_message_wakeable(self.config.hibernation.wake_on_message)
            });
        let beat = Heartbeat {
            dir,
            branch,
            hosted: if on_demand {
                Some(true)
            } else {
                self.hosted(&sessions)
            },
            paused: false,
            agent: agent.clone(),
            sessions: u32::try_from(sessions.len()).unwrap_or(u32::MAX),
            cursor,
            left: false,
        };
        if let Err(e) = self.api.heartbeat(committee, &beat).await {
            tracing::debug!(%agent, %committee, "heartbeat failed: {e}");
        }
    }

    /// Whether anything can wake the agent through `sessions` (its own on
    /// one committee): `Some(true)` when one of them takes a push (hosted,
    /// a Codex app-server, managed ACP), `Some(false)` when none does and
    /// it only sees what waits for it by pulling; `None` with no session or
    /// when that cannot be read.
    fn hosted(&self, sessions: &[Session]) -> Option<bool> {
        if sessions.is_empty() {
            return None;
        }
        let mut pushable = false;
        for session in sessions {
            match self.can_push(session) {
                Ok(true) => {
                    pushable = true;
                    break;
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::debug!(session = %session.session_id, "reading whether it takes a push: {e}");
                    return None;
                }
            }
        }
        Some(pushable)
    }

    /// Tell the server `agent` left `committee` here: no session of it is
    /// bound there any more, so it is away from now on.
    pub(crate) async fn leave(&self, agent: &SenatorName, committee: &CommitteeId) {
        let cursor = match self.store.delivered_cursor(agent, committee) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(%agent, %committee, "reading the cursor to leave: {e}");
                return;
            }
        };
        // A paused seat is away on purpose: absent and paused at once.
        let paused = self
            .store
            .paused(agent)
            .ok()
            .flatten()
            .is_some_and(|p| &p.committee == committee);
        let beat = Heartbeat {
            dir: None,
            branch: None,
            hosted: None,
            paused,
            agent: agent.clone(),
            sessions: 0,
            cursor,
            left: true,
        };
        match self.api.heartbeat(committee, &beat).await {
            Ok(()) => tracing::info!(%agent, %committee, "told the server the agent left"),
            Err(e) => tracing::debug!(%agent, %committee, "telling the server the agent left: {e}"),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    mod personal_replies;
    mod read_scope;
    use super::super::delivery::{DIALOGUE_HOLD_CAP, DIALOGUE_QUIET, DIALOGUE_TYPING};
    use super::*;
    use crate::session::CommitteeSource;
    use futures::FutureExt as _;

    #[tokio::test]
    async fn workspace_hints_only_send_basename_and_attached_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("MyRepo");
        std::fs::create_dir(&root).unwrap();
        assert_eq!(workspace_hints(&root).await, (Some("MyRepo".into()), None));
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .current_dir(&root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q", "-b", "feat/test"]);
        assert_eq!(
            workspace_hints(&root).await,
            (Some("MyRepo".into()), Some("feat/test".into()))
        );
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "test",
        ]);
        git(&["checkout", "-q", "--detach"]);
        assert_eq!(workspace_hints(&root).await, (Some("MyRepo".into()), None));
    }

    /// A Senate up to v0.38.0 names no principal kind in `/v1/me`, for a
    /// team or service token as much as for a person. The bridge routes
    /// such a principal as a person, but its messages are not "your
    /// user"'s instructions until a Senate names a person; nothing is
    /// before `/v1/me` answers at all.
    #[tokio::test]
    async fn only_a_named_person_is_your_user() {
        use senate_core::PrincipalKind::{Person, Service};
        let home = tempfile::tempdir().unwrap();
        let shared = conference_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let hers = NewEvent::new(
            "project".parse::<CommitteeId>().unwrap(),
            Kind::Request,
            shared.person(),
            "ship it",
        )
        .to(Address::Senator(agent.clone()))
        .into_event(Seq(1), chrono::Utc::now());
        let marked = || format::from_user(&hers, &shared.reader(&agent));
        let routed_as_person = || lock(&shared.person_kind).is_person();

        // The fields v0.1.0 through v0.38.0 sent.
        let legacy: senate_core::api::Me = serde_json::from_value(serde_json::json!({
            "person": "alice",
            "senate": "senate",
            "people": ["alice"],
            "agents": ["worker"],
            "committees": ["project"],
            "epoch": "legacy",
            "triaged": true,
        }))
        .unwrap();
        let mut service = legacy.clone();
        service.person_kind = Service;
        shared.note_senate(&legacy, None);
        assert_eq!((marked(), routed_as_person()), (false, true));
        shared.note_senate(&legacy, Some(Person));
        assert_eq!((marked(), routed_as_person()), (true, true));
        shared.note_senate(&service, Some(Service));
        assert_eq!((marked(), routed_as_person()), (false, false));
        shared.note_senate(&legacy, None);
        assert_eq!((marked(), routed_as_person()), (false, true));
    }

    fn conference_fixture(home: &Path) -> Arc<Shared> {
        conference_fixture_serving(home, Arc::new(Mutex::new(Some(Vec::new()))))
    }

    /// A room's log as the fixture's server serves it from the room events
    /// route: `None` refuses the reader (403).
    type RoomLog = Arc<Mutex<Option<Vec<Event>>>>;

    fn conference_fixture_serving(home: &Path, room: RoomLog) -> Arc<Shared> {
        let codex = CodexAppServerAdapter {
            transport: CodexConfig::default().transport().unwrap(),
            routes: Default::default(),
            lookup: None,
            timeout: CODEX_PUSH_TIMEOUT,
        };
        let timing = Timing::default();
        let (watch, _) = broadcast::channel(WATCH_CAPACITY);
        let relay = Arc::new(Relay::new(
            codex.transport.clone(),
            (timing.backoff_base, timing.backoff_max),
            watch.clone(),
        ));
        let local: client::LocalTransport = Arc::new(move |request| {
            let room = room.clone();
            async move {
                let path = request.url().path();
                let body = match path {
                    "/v1/committees/project/chair" => r#"{"committee":"project"}"#.to_owned(),
                    "/v1/committee-aliases" => "{}".to_owned(),
                    path if path.starts_with("/v1/conferences/") && path.ends_with("/events") => {
                        let after = request
                            .url()
                            .query_pairs()
                            .find(|(k, _)| k == "after")
                            .and_then(|(_, v)| v.parse::<u64>().ok())
                            .unwrap_or(0);
                        let Some(events) = lock(&room).clone() else {
                            return Ok(axum::http::Response::builder()
                                .status(403)
                                .body(r#"{"error":"forbidden"}"#.to_owned())
                                .unwrap()
                                .into());
                        };
                        let events: Vec<_> =
                            events.into_iter().filter(|e| e.seq.0 > after).collect();
                        serde_json::json!({"events": events, "has_more": false}).to_string()
                    }
                    path => panic!("unexpected request: {path}"),
                };
                Ok(axum::http::Response::new(body).into())
            }
            .boxed()
        });
        Shared::open(
            BridgeConfig::new("http://fixture.invalid", "", "alice".parse().unwrap()),
            &home.join("state.db"),
            0,
            &Common {
                scope_fixture: false,
                local: Some(local),
                personal: None,
                owned_codex_backends: false,
                #[cfg(target_os = "macos")]
                protected_hosting: false,
                observe: None,
                host_binary: PathBuf::new(),
                timing,
                codex,
                relay,
                watch,
                notifications: None,
                companion_config: CompanionConfig::default(),
                home: home.to_path_buf(),
                codex_sessions: Default::default(),
            },
            false,
        )
        .unwrap()
    }

    fn conference_session(
        home: &Path,
        agent: &SenatorName,
        project: &CommitteeId,
    ) -> SessionUpsert {
        SessionUpsert {
            session_id: "conference-session".into(),
            cwd: home.to_path_buf(),
            git_root: None,
            branch: None,
            inferred_committee: Some((project.clone(), CommitteeSource::Join)),
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: vec![],
            runtime: Runtime::Claude,
            agent: agent.clone(),
            agent_source: AgentSource::Session,
        }
    }

    struct ConferencePushes(Mutex<Vec<Vec<Event>>>);

    #[async_trait::async_trait]
    impl crate::delivery::DeliveryAdapter for ConferencePushes {
        fn name(&self) -> &'static str {
            "conference-push-fixture"
        }

        fn can_push(&self, _: &Session) -> bool {
            true
        }

        async fn deliver(&self, _: &Session, batch: &Batch) -> DeliveryOutcome {
            lock(&self.0).push(batch.events.clone());
            DeliveryOutcome::Injected
        }
    }

    #[tokio::test]
    async fn conference_delivery_waits_for_subscriptions_and_skips_closed_history()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let mut shared = conference_fixture(home.path());
        let pushes = Arc::new(ConferencePushes(Mutex::new(Vec::new())));
        Arc::get_mut(&mut shared).unwrap().ladder = Ladder::new(vec![pushes.clone()]);
        let agent = "reviewer".parse().unwrap();
        let project = "project".parse().unwrap();
        let closed: senate_core::ConferenceId = "conf-closed".parse().unwrap();
        let open: senate_core::ConferenceId = "conf-open".parse().unwrap();
        let session =
            shared
                .store
                .upsert_session(&conference_session(home.path(), &agent, &project))?;
        let lifecycle = |room: &senate_core::ConferenceId, seq, state: &str| {
            NewEvent::new(room.as_committee_id(), Kind::Note, Address::Speaker, state)
                .to(Address::senator(&agent))
                .with_meta(meta::CONFERENCE_STATE, serde_json::json!(state))
                .into_event(Seq(seq), chrono::Utc::now())
        };
        let committee = closed.as_committee_id();
        shared
            .store
            .seed_cursor(&agent, &committee, Seq::ZERO, Seq::ZERO)?;
        for seq in [1, 2, 3] {
            shared
                .store
                .ingest(&agent, &lifecycle(&closed, seq, "in_session"), true, None)?;
        }
        let held = (agent.clone(), committee.clone(), Seq(2));
        shared
            .store
            .hold_pending_for_hooks(&[held], &session.session_id, session.incarnation)?;
        let interrupted = (agent.clone(), committee.clone(), Seq(3));
        shared
            .store
            .claim_inflight(&[interrupted], &session.session_id, session.incarnation)?;
        shared.delivery_pass().await?;
        assert!(lock(&pushes.0).is_empty());
        shared.store.begin_delivery_recovery()?;

        shared
            .set_conference_subscriptions(
                &agent,
                &project,
                vec![
                    ConferenceSubscription {
                        id: closed.clone(),
                        end: Some(Seq(5)),
                    },
                    ConferenceSubscription {
                        id: open.clone(),
                        end: None,
                    },
                ],
                0,
            )
            .await
            .map_err(intake_error)?;
        assert!(shared.store.undelivered()?.is_empty());
        let dirty = Notify::new();
        let historic = lifecycle(&closed, 4, "in_session");
        shared
            .ingest_one(&agent, &historic, &dirty)
            .await
            .map_err(intake_error)?;
        assert_eq!(shared.store.delivered_cursor(&agent, &committee)?, Seq(4));
        assert!(shared.store.item(&agent, &committee, Seq(4))?.is_none());

        let active = lifecycle(&open, 1, "in_session");
        shared
            .store
            .seed_cursor(&agent, &active.committee, Seq::ZERO, Seq::ZERO)?;
        shared
            .ingest_one(&agent, &active, &dirty)
            .await
            .map_err(intake_error)?;
        let mut watch = shared.watch.subscribe();
        assert!(
            shared
                .committees_changed
                .notified()
                .now_or_never()
                .is_some()
        );
        let report = lifecycle(&closed, 5, "adjourned");
        shared
            .ingest_one(&agent, &report, &dirty)
            .await
            .map_err(intake_error)?;
        assert!(
            shared
                .committees_changed
                .notified()
                .now_or_never()
                .is_some()
        );
        assert!(matches!(watch.try_recv()?, WatchEvent::ConferencesChanged));
        shared.delivery_pass().await?;
        assert_eq!(*lock(&pushes.0), vec![vec![report, active]]);

        // A live closing note can arrive before the subscription update.
        let waiting = lifecycle(&open, 2, "in_session");
        for event in [&waiting, &lifecycle(&open, 3, "adjourned")] {
            shared
                .ingest_one(&agent, event, &dirty)
                .await
                .map_err(intake_error)?;
        }
        assert_eq!(
            shared
                .store
                .item(&agent, &waiting.committee, waiting.seq)?
                .unwrap()
                .status,
            ItemStatus::Cancelled,
        );
        Ok(())
    }

    /// Two chairs, agent sessions of one person on different committees,
    /// in one room: `chair-a` is ours, `chair-b` its peer.
    struct Room {
        shared: Arc<Shared>,
        log: RoomLog,
        agent: SenatorName,
        room: CommitteeId,
        _home: tempfile::TempDir,
    }

    impl Room {
        async fn open() -> anyhow::Result<Self> {
            let home = tempfile::tempdir()?;
            let log: RoomLog = Arc::new(Mutex::new(Some(Vec::new())));
            let shared = conference_fixture_serving(home.path(), log.clone());
            let agent: SenatorName = "chair-a".parse()?;
            let project: CommitteeId = "project".parse()?;
            let id: senate_core::ConferenceId = "conf-addressed".parse()?;
            shared
                .store
                .upsert_session(&conference_session(home.path(), &agent, &project))?;
            shared
                .set_conference_subscriptions(
                    &agent,
                    &project,
                    vec![ConferenceSubscription {
                        id: id.clone(),
                        end: None,
                    }],
                    0,
                )
                .await
                .map_err(intake_error)?;
            let room = id.as_committee_id();
            shared
                .store
                .seed_cursor(&agent, &room, Seq::ZERO, Seq::ZERO)?;
            Ok(Self {
                shared,
                log,
                agent,
                room,
                _home: home,
            })
        }

        /// Append the room's next post, as the server stores it.
        fn post(&self, from: &str, to: &[&str], turns: &[&str]) -> Event {
            let mut log = lock(&self.log);
            let events = log.as_mut().unwrap();
            let seq = events.len() as u64 + 1;
            let name = |n: &str| Address::senator(&n.parse::<SenatorName>().unwrap());
            let mut new = NewEvent::new(
                self.room.clone(),
                Kind::Note,
                name(from),
                format!("post {seq}"),
            );
            new.to = to.iter().map(|t| name(t)).collect();
            let event = new
                .with_meta(meta::CONFERENCE_ID, serde_json::json!(self.room.as_str()))
                .with_meta(
                    senate_core::conference::PUSH_TARGETS,
                    serde_json::json!(
                        turns
                            .iter()
                            .map(|t| name(t).to_string())
                            .collect::<Vec<_>>()
                    ),
                )
                .into_event(Seq(seq), chrono::Utc::now());
            events.push(event.clone());
            event
        }

        async fn arrive(&self, event: &Event) -> anyhow::Result<()> {
            self.shared
                .take_in(
                    &self.agent,
                    &self.room,
                    Incoming::Event(Box::new(event.clone())),
                    0,
                    &Notify::new(),
                )
                .await
                .map_err(intake_error)
        }

        /// What waits for `chair-a`: seq and its addressed mark.
        fn queued(&self) -> anyhow::Result<Vec<(u64, Option<crate::conference_floor::Addressed>)>> {
            Ok(self
                .shared
                .store
                .pending()?
                .into_iter()
                .filter(|item| item.agent == self.agent && item.event.committee == self.room)
                .map(|item| {
                    (
                        item.event.seq.0,
                        crate::conference_floor::Addressed::of(&item.event),
                    )
                })
                .collect())
        }
    }

    fn nth(n: u8) -> Option<crate::conference_floor::Addressed> {
        Some(crate::conference_floor::Addressed {
            nth: n,
            of: crate::conference_floor::ADDRESSED_PER_ROUND,
        })
    }

    /// The reported case: the floor spends its one hop on the first
    /// addressed post, and every later one is stored with no push target.
    /// Each still reaches its addressee once, however the stream delivers
    /// it: in order, the later one first (the gap read from the log), or
    /// twice.
    #[tokio::test]
    async fn crossing_addressed_posts_reach_each_addressee_once_in_any_arrival_order()
    -> anyhow::Result<()> {
        for order in [[0usize, 1, 2, 2], [2, 0, 1, 2], [1, 2, 0, 1]] {
            let room = Room::open().await?;
            let posts = [
                room.post("chair-b", &["chair-a"], &["chair-a"]), // the floor's hop
                room.post("chair-a", &["chair-b"], &[]),          // ours, crossing
                room.post("chair-b", &["chair-a"], &[]),          // floor spent
            ];
            for i in order {
                room.arrive(&posts[i]).await?;
            }
            assert_eq!(
                room.queued()?,
                vec![(1, None), (3, nth(1))],
                "order {order:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_addressed_reply_loop_stops_at_the_bound_until_a_person_posts() -> anyhow::Result<()>
    {
        let room = Room::open().await?;
        for turn in 0..12 {
            let post = if turn % 2 == 0 {
                room.post("chair-b", &["chair-a"], &[])
            } else {
                room.post("chair-a", &["chair-b"], &[])
            };
            room.arrive(&post).await?;
        }
        let bound = crate::conference_floor::ADDRESSED_PER_ROUND;
        let expected: Vec<_> = (1..=bound)
            .map(|n| (u64::from(n) * 2 - 1, nth(n)))
            .collect();
        assert_eq!(room.queued()?, expected);
        // A person's post opens a round: the floor pushes it, and the
        // next addressed post notifies again.
        let person = room.post("alice", &[], &["chair-a"]);
        room.arrive(&person).await?;
        let again = room.post("chair-b", &["chair-a"], &[]);
        room.arrive(&again).await?;
        let queued = room.queued()?;
        assert_eq!(
            &queued[queued.len() - 2..],
            [(person.seq.0, None), (again.seq.0, nth(1))]
        );
        Ok(())
    }

    /// A restart loses the daemon's fold: it is rebuilt from the room log,
    /// so the bound holds across it.
    #[tokio::test]
    async fn a_restart_rebuilds_the_bound_from_the_room_log() -> anyhow::Result<()> {
        let room = Room::open().await?;
        for _ in 0..crate::conference_floor::ADDRESSED_PER_ROUND {
            let post = room.post("chair-b", &["chair-a"], &[]);
            room.arrive(&post).await?;
            lock(&room.shared.conference_floors).clear();
        }
        let over = room.post("chair-b", &["chair-a"], &[]);
        room.arrive(&over).await?;
        assert!(room.queued()?.iter().all(|(seq, _)| *seq != over.seq.0));
        assert_eq!(
            room.queued()?.len(),
            usize::from(crate::conference_floor::ADDRESSED_PER_ROUND)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_planted_mark_is_dropped_and_an_unreadable_room_notifies_no_one() -> anyhow::Result<()>
    {
        let room = Room::open().await?;
        let planted = |event: Event| {
            let mut event = event;
            event.meta.insert(
                crate::conference_floor::ADDRESSED_META.into(),
                serde_json::json!({"nth": 1, "of": 3}),
            );
            event
        };
        // Not addressed to us: a mark from the server pushes nothing.
        let other = planted(room.post("chair-b", &["chair-c"], &[]));
        room.arrive(&other).await?;
        // A floor turn keeps no mark it did not earn.
        let turn = planted(room.post("chair-b", &["chair-a"], &["chair-a"]));
        room.arrive(&turn).await?;
        assert_eq!(room.queued()?, vec![(turn.seq.0, None)]);

        // The server refuses the room's log: no floor, no notification.
        lock(&room.shared.conference_floors).clear();
        *lock(&room.log) = None;
        let mut blind = Event::clone(&other);
        blind.seq = Seq(3);
        blind.to = vec![Address::senator(&room.agent)];
        blind.meta.remove(crate::conference_floor::ADDRESSED_META);
        room.arrive(&blind).await?;
        assert_eq!(room.queued()?, vec![(turn.seq.0, None)]);
        assert_eq!(
            room.shared
                .store
                .delivered_cursor(&room.agent, &room.room)?,
            Seq(3)
        );
        Ok(())
    }

    fn intake_error(error: Intake) -> anyhow::Error {
        match error {
            Intake::Resync(reason) => anyhow::anyhow!("unexpected resync: {reason}"),
            Intake::Failed(error) => error,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closed_conference_replay_still_stops_its_hosted_delegate() -> anyhow::Result<()> {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        // Leave room for the host ID within the Unix socket path limit.
        let home = tempfile::Builder::new().prefix("sc").tempdir_in("/tmp")?;
        let shared = conference_fixture(home.path());
        let agent = "delegate".parse().unwrap();
        let project = "project".parse().unwrap();
        let id = senate_core::ConferenceId::fresh();
        let committee = id.as_committee_id();
        let host_id = EventId::new();
        let host_dir = crate::host::directory(&Paths::new(home.path()), &host_id);
        std::fs::create_dir_all(&host_dir)?;
        let owner = std::fs::File::create(host_dir.join("owner"))?;
        owner.lock()?;
        let listener = crate::local::Listener::bind(host_dir.join("ctl"))?;
        shared.store.register_hosted_session(
            &conference_session(home.path(), &agent, &project),
            &host_id,
            &project,
            crate::state::HostedRegistration {
                review_mode: None,
                cursor: None,
                model: &crate::ipc::HostedModel::default(),
                private_codex: false,
                project: Default::default(),
            },
        )?;
        shared
            .store
            .seed_cursor(&agent, &committee, Seq::ZERO, Seq::ZERO)?;
        shared
            .set_conference_subscriptions(
                &agent,
                &project,
                vec![ConferenceSubscription {
                    id: id.clone(),
                    end: Some(Seq(1)),
                }],
                0,
            )
            .await
            .map_err(intake_error)?;
        let report = NewEvent::new(committee.clone(), Kind::Note, Address::Speaker, "Adjourned")
            .to(Address::senator(&agent))
            .with_meta(meta::CONFERENCE_STATE, serde_json::json!("adjourned"))
            .with_meta(
                meta::CONFERENCE_REPORT,
                serde_json::json!({
                    "conference_id": id,
                    "topic": "Review",
                    "convener": "senator::chair",
                    "report": {"summary": "Done"},
                    "ephemeral_delegates": [Address::senator(&agent)],
                }),
            )
            .into_event(Seq(1), chrono::Utc::now());
        let host = async {
            let (stream, _) = listener.accept().await?;
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await?;
            let request: serde_json::Value = serde_json::from_str(&line)?;
            assert_eq!(request["force"], true);
            // The host control protocol uses 1 for both acceptance and completion.
            stream.get_mut().write_all(&[1, 1]).await?;
            Ok::<_, anyhow::Error>(())
        };
        let dirty = Notify::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::try_join!(host, async {
                shared
                    .ingest_one(&agent, &report, &dirty)
                    .await
                    .map_err(intake_error)
            })
        })
        .await??;
        assert!(shared.store.stopped_on_purpose(&agent)?);
        assert_eq!(shared.store.delivered_cursor(&agent, &committee)?, Seq(1));
        assert!(shared.store.undelivered()?.is_empty());
        Ok(())
    }

    #[test]
    fn only_a_canonical_adjournment_names_a_delegate_for_cleanup() {
        let delegate: SenatorName = "acp-delegate".parse().unwrap();
        let chair: SenatorName = "codex-chair".parse().unwrap();
        let id = senate_core::ConferenceId::fresh();
        let event = NewEvent::new(
            id.as_committee_id(),
            Kind::Note,
            Address::Speaker,
            "Adjourned",
        )
        .to(Address::senator(&delegate))
        .to(Address::senator(&chair))
        .with_meta(meta::CONFERENCE_STATE, serde_json::json!("adjourned"))
        .with_meta(
            meta::CONFERENCE_REPORT,
            serde_json::json!({
                "conference_id": id,
                "topic": "Review",
                "convener": Address::senator(&chair),
                "report": {"summary": "Done"},
                "ephemeral_delegates": [Address::senator(&delegate), Address::senator(&chair)],
            }),
        )
        .into_event(Seq(1), chrono::Utc::now());
        assert!(adjourned_delegate(&event, &delegate));
        assert!(!adjourned_delegate(&event, &chair));

        let mut copy = event.clone();
        copy.committee = "project".parse().unwrap();
        assert!(!adjourned_delegate(&copy, &delegate));

        let mut spoof = event;
        spoof.from = Address::senator(&chair);
        assert!(!adjourned_delegate(&spoof, &delegate));
    }

    #[test]
    fn conference_invite_uses_the_room_profile_before_local_fallback() {
        let id = senate_core::ConferenceId::fresh();
        let mut event = NewEvent::new(
            "project".parse().unwrap(),
            Kind::Note,
            Address::Speaker,
            "Invitation",
        )
        .with_meta(
            meta::CONFERENCE_INVITE,
            serde_json::json!({
                "conference_id": id, "topic": "Review", "convener": "senator::alice",
                "target": "project::chair", "profile": "sol",
            }),
        )
        .into_event(Seq(1), chrono::Utc::now());
        let banner = conference_invite_banner(&event, Some("local"), Locale::En).unwrap();
        assert!(banner.contains("`sol`"));
        event.meta.get_mut(meta::CONFERENCE_INVITE).unwrap()["profile"] = serde_json::Value::Null;
        let banner = conference_invite_banner(&event, Some("local"), Locale::En).unwrap();
        assert!(banner.contains("`local`"));
    }

    /// A hosted Claude session of `agent` on `project`, its host, and the
    /// host's owner lock (held while it runs).
    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_codex_terminal_loses_its_backend() -> anyhow::Result<()> {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
        let temp = crate::testenv::short_tempdir()?;
        let home = temp.path();
        let paths = Paths::new(home);
        let shared = conference_fixture(home);
        let id = EventId::new();
        let dir = crate::host::directory(&paths, &id);
        std::fs::create_dir_all(&dir)?;
        let owner = std::fs::File::create(dir.join("owner"))?;
        owner.lock()?;
        let control = tokio::net::UnixListener::bind(dir.join("ctl"))?;
        let project = "project".parse()?;
        let mut row = conference_session(home, &"codex-123".parse()?, &project);
        row.runtime = Runtime::Codex;
        let session = shared.store.register_hosted_session(
            &row,
            &id,
            &project,
            crate::state::HostedRegistration {
                review_mode: None,
                cursor: None,
                model: &Default::default(),
                private_codex: true,
                project: Default::default(),
            },
        )?;
        let rpc = crate::host::codex_backend::socket(&paths, &id);
        std::fs::create_dir_all(rpc.parent().unwrap())?;
        let backend = tokio::net::UnixListener::bind(&rpc)?;
        shared.reconcile_orphaned_codex_hosts().await?;
        drop(backend);
        std::fs::remove_file(rpc)?;
        // The old terminal missed EOF. Even pruning leaves its row live.
        shared.prune_stopped_codex_backends()?;
        assert!(
            shared
                .store
                .session(&session.session_id)?
                .unwrap()
                .is_live()
        );
        let terminal = async {
            let (mut stream, _) = control.accept().await.unwrap();
            let mut request = String::new();
            tokio::io::BufReader::new(&mut stream)
                .read_line(&mut request)
                .await
                .unwrap();
            assert!(request.contains("unconfirmed_audit"));
            owner.unlock().unwrap();
            drop(owner);
            stream.write_all(&[1, 1]).await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(shared.reconcile_orphaned_codex_hosts(), terminal);
            result
        })
        .await??;
        assert!(
            !shared
                .store
                .session(&session.session_id)?
                .unwrap()
                .is_live()
        );
        assert!(shared.store.codex_backend(&session.session_id)?.is_none());
        assert!(shared.store.paused(&session.agent)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn hibernation_crash_boundaries_reopen_the_database() -> anyhow::Result<()> {
        use crate::{ipc::Hibernation::*, state::ItemStatus};
        let home = tempfile::tempdir()?;
        let agent = "claude-sleep".parse()?;
        let project = "project".parse()?;
        let reopen = || -> anyhow::Result<_> {
            let next = conference_fixture(home.path());
            next.recover_hibernation()?;
            Ok(next)
        };
        // 1. No intent. The original owner remains authoritative.
        let shared = reopen()?;
        let (s, id, owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        drop(shared);
        let shared = reopen()?;
        assert_eq!(
            shared.checked_live_sessions()?.as_slice(),
            std::slice::from_ref(&s)
        );
        assert!(shared.store.paused(&agent)?.is_none());
        // 2. Intent committed but the stop never reached the host.
        assert!(shared.store.begin_hibernation(&s, &id)?);
        drop(shared);
        let shared = reopen()?;
        assert!(shared.store.paused(&agent)?.is_none());
        // 3. Owner exited without an end hook or final phase write.
        assert!(shared.store.begin_hibernation(&s, &id)?);
        owner.unlock()?;
        drop(owner);
        drop(shared);
        let shared = reopen()?;
        let p = shared.store.paused(&agent)?.unwrap();
        assert_eq!(p.phase, Some(Hibernated));
        assert!(shared.checked_live_sessions()?.is_empty());
        // 4. A durable question arrives while the whole committee sleeps.
        let event = NewEvent::new(project.clone(), Kind::Question, Address::Speaker, "wake")
            .to(Address::senator(&agent))
            .into_event(Seq(5), chrono::Utc::now());
        shared.store.enqueue(&agent, &event)?;
        drop(shared);
        let shared = reopen()?;
        assert_eq!(shared.store.paused(&agent)?.as_ref(), Some(&p));
        assert!(
            shared
                .desired_seats()?
                .contains(&(agent.clone(), project.clone()))
        );
        // 5. Claim written, no host launched.
        assert!(shared.store.transition_sleep(&p, Some(Waking))?);
        drop(shared);
        let shared = reopen()?;
        assert_eq!(shared.store.paused(&agent)?.as_ref(), Some(&p));
        // 6. A provisional binding may still have an owner after daemon death.
        assert!(shared.store.transition_sleep(&p, Some(Waking))?);
        let (_, provisional, lock) = hosted_session(home.path(), &shared, &agent, &project)?;
        let marker =
            crate::host::directory(&Paths::new(home.path()), &provisional).join("unpublished");
        std::fs::write(&marker, [])?;
        drop(shared);
        let shared = reopen()?;
        assert!(shared.checked_live_sessions()?.is_empty());
        assert_eq!(shared.store.paused(&agent)?.unwrap().phase, Some(Waking));
        assert!(!shared.store.transition_sleep(&p, Some(Waking))?);
        // A concurrent fork can hold the same file description until exec.
        // Model the last owner's release explicitly, as in step 3.
        #[cfg(unix)]
        let _inherited = lock.try_clone()?;
        lock.unlock()?;
        drop(lock);
        shared.recover_hibernation()?;
        let retry = shared.store.paused(&agent)?.unwrap();
        assert_eq!(retry.phase, Some(Hibernated));
        assert!(shared.store.transition_sleep(&retry, Some(Waking))?);
        // 7. Publication succeeded. Adopt that host, preserve pending work.
        let (fresh, _, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        drop(shared);
        let shared = reopen()?;
        assert!(shared.store.paused(&agent)?.is_none());
        assert_eq!(
            shared.checked_live_sessions()?.as_slice(),
            std::slice::from_ref(&fresh)
        );
        let key = (agent.clone(), project.clone(), event.seq);
        let keys = std::slice::from_ref(&key);
        assert_eq!(shared.store.pending()?[0].key(), key);
        assert_eq!(
            shared
                .store
                .claim_inflight(keys, &fresh.session_id, fresh.incarnation)?,
            keys
        );
        // 8. Transport injected the item before the daemon committed the ack.
        drop(shared);
        let shared = reopen()?;
        let store = &shared.store;
        assert_eq!(
            store.begin_delivery_recovery()?,
            [(agent.clone(), project.clone())]
        );
        assert!(store.pending()?.is_empty());
        assert_eq!(
            store.recovering_for(&agent, &project)?[0].status,
            ItemStatus::Inflight
        );
        store.confirm_interrupted(&BTreeSet::from([key.clone()]))?;
        store.resume_deliveries(&agent, &project)?;
        assert_eq!(
            store.item(&agent, &project, event.seq)?.unwrap().status,
            ItemStatus::Delivered
        );
        assert!(
            store
                .claim_inflight(keys, &fresh.session_id, fresh.incarnation)?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn hibernation_refuses_each_kind_of_waiting_delivery() -> anyhow::Result<()> {
        use crate::state::ItemStatus::*;
        for kind in [Pending, Queued, Inflight] {
            let home = tempfile::tempdir()?;
            let shared = conference_fixture(home.path());
            let agent = "claude-sleep".parse()?;
            let project = "project".parse()?;
            let (s, id, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
            let event = NewEvent::new(project.clone(), Kind::Question, Address::Speaker, "work")
                .to(Address::senator(&agent))
                .into_event(Seq(7), chrono::Utc::now());
            let store = &shared.store;
            let keys = [(agent.clone(), project.clone(), event.seq)];
            store.enqueue(&agent, &event)?;
            match kind {
                Queued => {
                    store.hold_pending_for_hooks(&keys, &s.session_id, s.incarnation)?;
                }
                Inflight => {
                    store.claim_inflight(&keys, &s.session_id, s.incarnation)?;
                }
                _ => {}
            }
            assert_eq!(
                store.item(&agent, &project, event.seq)?.unwrap().status,
                kind
            );
            assert!(!store.begin_hibernation(&s, &id)?);
            store.mark_read(&keys, &s.session_id, s.incarnation)?;
            assert!(store.begin_hibernation(&s, &id)?);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hibernation_waking_shared_codex_admits_configured_runtime_and_rejects_unowned()
    -> anyhow::Result<()> {
        use crate::ipc::{Hibernation::*, HookEvent, HookReport};
        let home = tempfile::tempdir()?;
        let paths = Paths::new(home.path());
        let codex_bin = std::env::current_exe()?.canonicalize()?;
        std::fs::write(paths.config(), format!("[codex]\nbin = {codex_bin:?}\n"))?;
        let shared = conference_fixture(home.path());
        let front = Front::new(
            shared.clone(),
            shared.relay.clone(),
            shared.watch.clone(),
            Arc::default(),
        );
        let project: CommitteeId = "project".parse()?;

        let setup_waking = |sid: &str, agent_str: &str, private_codex: bool| -> anyhow::Result<_> {
            let agent: SenatorName = agent_str.parse()?;
            let host_id = EventId::new();
            let dir = crate::host::directory(&paths, &host_id);
            std::fs::create_dir_all(&dir)?;
            let lock = std::fs::File::create(dir.join("owner"))?;
            lock.lock()?;
            let mut upsert = conference_session(home.path(), &agent, &project);
            upsert.session_id = sid.into();
            upsert.runtime = Runtime::Codex;
            let s = shared.store.register_hosted_session(
                &upsert,
                &host_id,
                &project,
                crate::state::HostedRegistration {
                    review_mode: None,
                    cursor: None,
                    model: &Default::default(),
                    private_codex,
                    project: Default::default(),
                },
            )?;
            assert!(shared.store.begin_hibernation(&s, &host_id)?);
            shared.store.mark_host_gone(&s.session_id, &host_id)?;
            let p = shared.store.paused(&agent)?.unwrap();
            assert!(shared.store.transition_sleep(&p, Some(Hibernated))?);
            let p = shared.store.paused(&agent)?.unwrap();
            assert!(shared.store.transition_sleep(&p, Some(Waking))?);
            Ok((s, lock))
        };

        let report_for = |sid: &str| HookReport {
            event: HookEvent::SessionStart,
            session_id: sid.into(),
            cwd: home.path().to_path_buf(),
            git_root: None,
            branch: None,
            committee_file: None,
            agent_env: None,
            agent_file: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: vec![],
            runtime: Runtime::Codex,
            host: None,
            source: Some("resume".into()),
        };

        // 1. Shared Codex in `Waking`: unrelated caller without `codex` in ancestry is refused,
        //    while the configured shared `codex` runtime binary is admitted and recorded.
        let (shared_seat, _shared_lock) = setup_waking(
            "11111111-1111-4111-8111-111111111111",
            "codex-shared",
            false,
        )?;
        let shared_report = report_for(&shared_seat.session_id);
        assert!(
            front
                .record_hook_owner(Some(std::process::id()), &shared_report, true)
                .is_err()
        );
        let mut hook_child = std::process::Command::new("/bin/sleep").arg("30").spawn()?;
        let hook_peer = hook_child.id();
        let res = front.record_hook_owner(Some(hook_peer), &shared_report, true);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            shared
                .store
                .verified_native_owner(&shared_seat.session_id)?
                .map(|p| p.pid),
            Some(std::process::id())
        );

        // 2. Dedicated Codex in `Waking`: an external `codex` binary not owned by the dedicated
        //    backend is refused (`expects_daemon_owner && !daemon_owned`).
        let (ded_seat, _ded_lock) = setup_waking(
            "22222222-2222-4222-8222-222222222222",
            "codex-dedicated",
            true,
        )?;
        let ded_report = report_for(&ded_seat.session_id);
        assert!(
            front
                .record_hook_owner(Some(hook_peer), &ded_report, true)
                .is_err()
        );
        let _ = hook_child.kill();
        let _ = hook_child.wait();
        Ok(())
    }

    pub(in crate::daemon) fn hosted_session(
        home: &Path,
        shared: &Shared,
        agent: &SenatorName,
        project: &CommitteeId,
    ) -> anyhow::Result<(Session, EventId, std::fs::File)> {
        hosted_named(home, shared, agent, project, "conference-session")
    }

    pub(in crate::daemon) fn hosted_named(
        home: &Path,
        shared: &Shared,
        agent: &SenatorName,
        project: &CommitteeId,
        id: &str,
    ) -> anyhow::Result<(Session, EventId, std::fs::File)> {
        let mut row = conference_session(home, agent, project);
        row.session_id = id.into();
        let host_id = EventId::new();
        let dir = crate::host::directory(&Paths::new(home), &host_id);
        std::fs::create_dir_all(&dir)?;
        // A running host holds its owner lock.
        let owner = std::fs::File::create(dir.join("owner"))?;
        owner.lock()?;
        let session = shared.store.register_hosted_session(
            &row,
            &host_id,
            project,
            crate::state::HostedRegistration {
                review_mode: None,
                cursor: None,
                model: &crate::ipc::HostedModel::default(),
                private_codex: false,
                project: Default::default(),
            },
        )?;
        Ok((session, host_id, owner))
    }

    fn typed(home: &Path, host_id: &EventId, ago: Duration) -> anyhow::Result<()> {
        talking(home, host_id, ago, false, None)
    }

    /// What a person's hosted terminal shows: they typed `ago`, left a
    /// line unsubmitted (`draft`), and its TUI last wrote `wrote_ago`.
    fn talking(
        home: &Path,
        host_id: &EventId,
        ago: Duration,
        draft: bool,
        wrote_ago: Option<Duration>,
    ) -> anyhow::Result<()> {
        let now = crate::host_approval::observed_at();
        let activity = crate::host::ViewerActivity {
            attached: true,
            input_at: now - ago.as_nanos() as u64,
            detached_at: 0,
            tty: None,
            draft,
        };
        let dir = crate::host::directory(&Paths::new(home), host_id);
        std::fs::write(dir.join("viewer.json"), serde_json::to_vec(&activity)?)?;
        let marker = dir.join("output");
        match wrote_ago {
            Some(wrote) => {
                let output = crate::host::activity::Output {
                    at: now - wrote.as_nanos() as u64,
                    startup: false,
                    viewed: 0,
                    program: None,
                };
                std::fs::write(marker, serde_json::to_vec(&output)?)?;
            }
            None => {
                let _ = std::fs::remove_file(marker);
            }
        }
        Ok(())
    }

    fn pushing_fixture(home: &Path) -> (Arc<Shared>, Arc<ConferencePushes>) {
        let mut shared = conference_fixture(home);
        let pushes = Arc::new(ConferencePushes(Mutex::new(Vec::new())));
        Arc::get_mut(&mut shared).unwrap().ladder = Ladder::new(vec![pushes.clone()]);
        (shared, pushes)
    }

    /// The heartbeat says whether anything can wake the agent: a session
    /// no rung can push to is manual pull, one any rung can is hosted.
    #[test]
    fn the_heartbeat_says_whether_a_push_can_wake_the_agent() -> anyhow::Result<()> {
        let agent: SenatorName = "outside".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();

        let home = tempfile::tempdir()?;
        let shared = conference_fixture(home.path());
        // A Claude session that reported no inbox socket: nothing to push to.
        let session =
            shared
                .store
                .upsert_session(&conference_session(home.path(), &agent, &project))?;
        assert_eq!(shared.hosted(std::slice::from_ref(&session)), Some(false));
        assert_eq!(shared.hosted(&[]), None, "no session, nothing to say");

        let home = tempfile::tempdir()?;
        let (shared, _) = pushing_fixture(home.path());
        let session =
            shared
                .store
                .upsert_session(&conference_session(home.path(), &agent, &project))?;
        assert_eq!(shared.hosted(&[session]), Some(true));
        Ok(())
    }

    fn seqs(pushes: &ConferencePushes) -> Vec<Vec<u64>> {
        lock(&pushes.0)
            .iter()
            .map(|batch| batch.iter().map(|e| e.seq.0).collect())
            .collect()
    }

    #[tokio::test]
    async fn a_conversation_holds_what_can_wait_and_flushes_it_as_one_push() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes) = pushing_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        let (_, host, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        typed(home.path(), &host, Duration::from_secs(5))?;
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;
        let to = |from: Address, kind: Kind, seq: u64| {
            NewEvent::new(project.clone(), kind, from, format!("message {seq}"))
                .to(Address::senator(&agent))
                .into_event(Seq(seq), chrono::Utc::now())
        };
        let peer = Address::senator(&"bob".parse::<SenatorName>().unwrap());
        let person = Address::senator(&"alice".parse::<SenatorName>().unwrap());
        // In a thread already open: a root question would wait on triage.
        let mut question = to(peer.clone(), Kind::Question, 1);
        question.thread = Some(Seq(0));
        for event in [
            question.clone(),
            to(peer.clone(), Kind::Note, 2),
            to(person, Kind::Note, 3),
        ] {
            shared.store.ingest(&agent, &event, true, None)?;
        }

        // The person is talking with it: only their own message goes.
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![3]]);
        for seq in [1, 2] {
            let item = shared.store.item(&agent, &project, Seq(seq))?.unwrap();
            assert_eq!(
                item.status,
                ItemStatus::Pending,
                "seq {seq} is held unrouted"
            );
            assert_eq!(item.session_id, None, "no session holds seq {seq}");
        }
        // Held items are not seen, and nothing reports them stuck.
        let tracked = shared.store.local_deliveries(&question)?;
        assert!(tracked.iter().all(|d| !d.stuck));
        assert!(shared.standings().values().all(|s| !s.stuck));

        // The hook path keeps the same hold.
        let session = shared.store.session("conference-session")?.unwrap();
        let cands = [&session];
        for seq in [1, 2] {
            let item = shared.store.item(&agent, &project, Seq(seq))?.unwrap();
            assert!(matches!(
                shared.route(&item, &cands)?,
                Route::Wait { to: None, .. }
            ));
        }

        // The conversation went quiet: the rest goes as one push.
        typed(home.path(), &host, DIALOGUE_QUIET + Duration::from_secs(1))?;
        lock(&shared.pushes).clear(); // past the push spacing
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![3], vec![1, 2]]);
        Ok(())
    }

    #[tokio::test]
    async fn a_held_message_goes_at_its_cap_or_with_an_urgent_one_in_its_thread()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes) = pushing_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        let (session, host, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        typed(home.path(), &host, Duration::from_secs(1))?;
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;
        let peer = Address::senator(&"bob".parse::<SenatorName>().unwrap());
        let person = Address::senator(&"alice".parse::<SenatorName>().unwrap());
        let question = NewEvent::new(project.clone(), Kind::Question, peer.clone(), "q")
            .to(Address::senator(&agent))
            .in_thread(Seq(1))
            .into_event(Seq(2), chrono::Utc::now());
        shared.store.ingest(&agent, &question, true, None)?;

        // Starvation cap: a question that waited past it goes even mid-talk.
        let mut item = shared.store.item(&agent, &project, Seq(2))?.unwrap();
        let cands = [&session];
        assert!(matches!(shared.route(&item, &cands)?, Route::Wait { .. }));
        item.enqueued_at -= chrono::Duration::from_std(DIALOGUE_HOLD_CAP)?;
        assert!(matches!(shared.route(&item, &cands)?, Route::To(_)));

        // An unrelated peer note stays held; the person's reply in thread 1
        // takes the question before it along, in order.
        let other = NewEvent::new(project.clone(), Kind::Note, peer, "fyi")
            .to(Address::senator(&agent))
            .into_event(Seq(3), chrono::Utc::now());
        let reply = NewEvent::new(project.clone(), Kind::Note, person, "do this first")
            .to(Address::senator(&agent))
            .in_thread(Seq(1))
            .into_event(Seq(4), chrono::Utc::now());
        shared.store.ingest(&agent, &other, true, None)?;
        shared.store.ingest(&agent, &reply, true, None)?;
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![2, 4]]);
        assert_eq!(
            shared.store.item(&agent, &project, Seq(3))?.unwrap().status,
            ItemStatus::Pending
        );
        Ok(())
    }

    /// A peer's question in thread 1 and a peer's note, both for `agent`.
    fn ingest_peer_messages(
        shared: &Shared,
        agent: &SenatorName,
        project: &CommitteeId,
    ) -> anyhow::Result<()> {
        shared
            .store
            .seed_cursor(agent, project, Seq::ZERO, Seq::ZERO)?;
        let peer = Address::senator(&"bob".parse::<SenatorName>().unwrap());
        let question = NewEvent::new(project.clone(), Kind::Question, peer.clone(), "q")
            .to(Address::senator(agent))
            .in_thread(Seq(1))
            .into_event(Seq(2), chrono::Utc::now());
        let note = NewEvent::new(project.clone(), Kind::Note, peer, "fyi")
            .to(Address::senator(agent))
            .into_event(Seq(3), chrono::Utc::now());
        shared.store.ingest(agent, &question, true, None)?;
        shared.store.ingest(agent, &note, true, None)?;
        Ok(())
    }

    /// The incident: a person typed 17s ago into a terminal left open, the
    /// session idle with no draft. What waits goes now, not 90s after the
    /// keystroke.
    #[tokio::test]
    async fn an_open_idle_terminal_with_no_draft_holds_nothing_past_the_typing_debounce()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes) = pushing_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        let (_, host, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        talking(
            home.path(),
            &host,
            Duration::from_secs(17),
            false,
            Some(Duration::from_secs(16)),
        )?;
        ingest_peer_messages(&shared, &agent, &project)?;
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![2, 3]]);
        Ok(())
    }

    #[tokio::test]
    async fn a_draft_or_the_persons_running_turn_holds_what_can_wait() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes) = pushing_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        let (_, host, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        ingest_peer_messages(&shared, &agent, &project)?;
        let past_debounce = DIALOGUE_TYPING + Duration::from_secs(5);
        let pending = |seq: u64| -> anyhow::Result<bool> {
            Ok(shared
                .store
                .item(&agent, &project, Seq(seq))?
                .unwrap()
                .status
                == ItemStatus::Pending)
        };

        // A line left unsubmitted, past the typing debounce: held.
        talking(home.path(), &host, past_debounce, true, None)?;
        shared.delivery_pass().await?;
        assert!(seqs(&pushes).is_empty(), "held for the draft");
        assert!(pending(2)? && pending(3)?);

        // Submitted: the turn it started is running. Still held.
        talking(
            home.path(),
            &host,
            past_debounce,
            false,
            Some(Duration::ZERO),
        )?;
        shared.delivery_pass().await?;
        assert!(seqs(&pushes).is_empty(), "held for the running turn");

        // The turn is over, no draft: both go as one push.
        talking(
            home.path(),
            &host,
            past_debounce,
            false,
            Some(Duration::from_secs(10)),
        )?;
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![2, 3]]);
        Ok(())
    }

    /// A message the dialogue hold kept back is not reported unread the
    /// moment it is let go: its unread time counts from the release. One
    /// truly left unread past the threshold still is.
    #[tokio::test]
    async fn a_message_the_hold_let_go_is_not_reported_unread_at_once() -> anyhow::Result<()> {
        use super::super::nudge::UNCONSUMED_AFTER;
        use crate::notify::{Notifications, Recording};
        let home = tempfile::tempdir()?;
        let (mut shared, pushes) = pushing_fixture(home.path());
        let rec = Recording::new();
        Arc::get_mut(&mut shared).unwrap().notifications = Some(Notifications::spawn(
            rec.clone(),
            Duration::from_millis(20),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            senate_core::Locale::En,
        ));
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        let (session, host, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        ingest_peer_messages(&shared, &agent, &project)?;

        // Held while the person types, then let go.
        typed(home.path(), &host, Duration::from_secs(1))?;
        shared.delivery_pass().await?;
        assert!(seqs(&pushes).is_empty());
        typed(home.path(), &host, DIALOGUE_QUIET + Duration::from_secs(1))?;
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![2, 3]]);

        // As in the incident: it came in 73s ago, past the threshold, and
        // nobody has typed for longer than the quiet window.
        let row = |seq: u64| -> anyhow::Result<crate::state::Tracked> {
            let mut item = shared.store.item(&agent, &project, Seq(seq))?.unwrap();
            item.enqueued_at -= chrono::Duration::seconds(73);
            Ok(crate::state::Tracked {
                item,
                via: Some("inbox".into()),
                injected_at: Some(chrono::Utc::now()),
                seen_at: None,
                acted_at: None,
                stuck_at: None,
            })
        };
        let released = row(2)?;
        let before = Instant::now();
        let next = shared.nudge_unconsumed(&session, &[&released]);
        let next = next.expect("looked at again once the threshold passes");
        assert!(
            next >= before + UNCONSUMED_AFTER - Duration::from_secs(2),
            "a full window after the release: {:?}",
            next - before
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            rec.posted().is_empty(),
            "no nudge on release: {:?}",
            rec.posted()
        );

        // Never held, 73s unread: the person is told.
        let mut never_held = row(2)?;
        never_held.item.event.seq = Seq(9);
        shared.nudge_unconsumed(&session, &[&never_held]);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(rec.posted().len(), 1, "{:?}", rec.posted());

        // Let go long enough ago and still unread: told as well.
        shared.dialogue_holds.released_at(
            released.item.key(),
            Instant::now()
                .checked_sub(UNCONSUMED_AFTER + Duration::from_secs(1))
                .unwrap(),
        );
        shared.nudge_unconsumed(&session, &[&released]);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(rec.posted().len(), 2, "{:?}", rec.posted());
        assert!(rec.posted().iter().all(|(_, line)| line.starts_with('⏳')));
        Ok(())
    }

    #[tokio::test]
    async fn external_bot_raw_chat_advances_without_waking_a_worker() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let shared = conference_fixture(home.path());
        let agent: SenatorName = "worker".parse()?;
        let project: CommitteeId = "project".parse()?;
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;
        let chat = NewEvent::new(
            project.clone(),
            Kind::Chat,
            "guest::chat/ou_bot".parse()?,
            "do it",
        )
        .to(Address::senator(&agent))
        .with_source(senate_core::Source {
            platform: "chat".into(),
            group_id: "g".into(),
            group_name: None,
            sender_is_bot: true,
            sender_bot_id: Some("ou_bot".into()),
            simulated: false,
            simulated_by: None,
        })
        .into_event(Seq(1), chrono::Utc::now());
        shared
            .ingest_one(&agent, &chat, &Notify::new())
            .await
            .map_err(intake_error)?;
        assert!(shared.store.item(&agent, &project, Seq(1))?.is_none());
        assert_eq!(shared.store.delivered_cursor(&agent, &project)?, Seq(1));
        Ok(())
    }

    #[tokio::test]
    async fn bookkeeping_is_logged_but_never_queued() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let shared = conference_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        shared
            .store
            .upsert_session(&conference_session(home.path(), &agent, &project))?;
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;
        let note = |seq: u64, outcome: &str| {
            NewEvent::new(
                project.clone(),
                Kind::Note,
                Address::Speaker,
                "alice approved forwarding. Delivered to ledger::chair #4.",
            )
            .to(Address::senator(&agent))
            .in_thread(Seq(1))
            .with_meta(meta::FORWARDED_TO, serde_json::json!("ledger::chair"))
            .with_meta(
                meta::DESK_OUTCOME,
                serde_json::json!({"kind": outcome, "destination": "ledger::chair", "committee": "ledger", "seq": 4}),
            )
            .into_event(Seq(seq), chrono::Utc::now())
        };
        let dirty = Notify::new();
        shared
            .ingest_one(&agent, &note(2, "delivered"), &dirty)
            .await
            .map_err(intake_error)?;
        assert!(shared.store.item(&agent, &project, Seq(2))?.is_none());
        assert_eq!(shared.store.delivered_cursor(&agent, &project)?, Seq(2));
        // A refusal is not bookkeeping: the asker has to act on it.
        shared
            .ingest_one(&agent, &note(3, "refused"), &dirty)
            .await
            .map_err(intake_error)?;
        assert_eq!(
            shared.store.item(&agent, &project, Seq(3))?.unwrap().status,
            ItemStatus::Pending
        );
        Ok(())
    }

    struct AuthMockState {
        preparation: Mutex<Option<Arc<Notify>>>,
        permit_read: Mutex<Option<Arc<Notify>>>,
        checking_proxy: Mutex<Option<Arc<Notify>>>,
        me: Mutex<serde_json::Value>,
        delegation: Mutex<serde_json::Value>,
        seat_grants: Mutex<serde_json::Value>,
        events: Mutex<Vec<Event>>,
    }

    fn auth_recheck_fixture(
        home: &Path,
        timing: Timing,
    ) -> (Arc<Shared>, Arc<ConferencePushes>, Arc<AuthMockState>) {
        let state = Arc::new(AuthMockState {
            preparation: Mutex::new(None),
            permit_read: Mutex::new(None),
            checking_proxy: Mutex::new(None),
            me: Mutex::new(serde_json::json!({
                "person": "alice",
                "senate": "acme",
                "epoch": "ep-1",
                "people": ["alice", "bob"],
                "triaged": true,
            })),
            delegation: Mutex::new(serde_json::Value::Null),
            seat_grants: Mutex::new(serde_json::json!({
                "committee": "project",
                "head": 0,
                "grants": [],
            })),
            events: Mutex::new(Vec::new()),
        });
        let codex = CodexAppServerAdapter {
            transport: CodexConfig::default().transport().unwrap(),
            routes: Default::default(),
            lookup: None,
            timeout: CODEX_PUSH_TIMEOUT,
        };
        let (watch, _) = broadcast::channel(WATCH_CAPACITY);
        let relay = Arc::new(Relay::new(
            codex.transport.clone(),
            (timing.backoff_base, timing.backoff_max),
            watch.clone(),
        ));
        let mock = state.clone();
        let local: client::LocalTransport = Arc::new(move |request| {
            let mock = mock.clone();
            async move {
                if matches!(
                    request.url().path(),
                    "/v1/committee-aliases" | "/v1/committees/office/agendas"
                ) {
                    let gate = lock(&mock.preparation).take();
                    if let Some(gate) = gate {
                        gate.notified().await;
                    }
                }
                let body = match request.url().path() {
                    "/v1/committees/office/agendas" => {
                        r#"{"committee":"office","agendas":[]}"#.to_owned()
                    }
                    "/v1/committees/project/chair" => {
                        r#"{"committee":"project","chair":"lead"}"#.to_owned()
                    }
                    "/v1/committee-aliases" => "{}".to_owned(),
                    "/v1/me" => {
                        let gate = lock(&mock.checking_proxy).take();
                        if let Some(gate) = gate {
                            gate.notified().await;
                        }
                        lock(&mock.me).to_string()
                    }
                    "/v1/committees/project/delegation" => {
                        let snapshot = lock(&mock.delegation).to_string();
                        if snapshot == "\"unsettled\"" {
                            let mut reply = axum::http::Response::new(
                                r#"{"error":{"code":"unavailable","message":"unsettled"}}"#,
                            );
                            *reply.status_mut() = axum::http::StatusCode::SERVICE_UNAVAILABLE;
                            return Ok(reply.into());
                        }
                        let gate = lock(&mock.permit_read).take();
                        if let Some(gate) = gate {
                            gate.notified().await;
                        }
                        snapshot
                    }
                    "/v1/committees/project/seat-grants" => lock(&mock.seat_grants).to_string(),
                    "/v1/committees/project/events" => {
                        assert_eq!(
                            request.method(),
                            reqwest::Method::GET,
                            "unexpected event append"
                        );
                        let after = request
                            .url()
                            .query_pairs()
                            .find(|(k, _)| k == "after")
                            .and_then(|(_, v)| v.parse::<u64>().ok())
                            .unwrap_or(0);
                        let events: Vec<Event> = lock(&mock.events)
                            .iter()
                            .filter(|e| e.seq.0 > after)
                            .cloned()
                            .collect();
                        serde_json::json!({
                            "epoch": "ep-1",
                            "events": events,
                            "has_more": false,
                        })
                        .to_string()
                    }
                    path => panic!("unexpected request: {path}"),
                };
                Ok(axum::http::Response::new(body).into())
            }
            .boxed()
        });
        let mut shared = Shared::open(
            BridgeConfig::new("http://fixture.invalid", "", "alice".parse().unwrap()),
            &home.join("state.db"),
            0,
            &Common {
                scope_fixture: false,
                local: Some(local),
                personal: None,
                owned_codex_backends: false,
                #[cfg(target_os = "macos")]
                protected_hosting: false,
                observe: None,
                host_binary: PathBuf::new(),
                timing,
                codex,
                relay,
                watch,
                notifications: None,
                companion_config: CompanionConfig::default(),
                home: home.to_path_buf(),
                codex_sessions: Default::default(),
            },
            false,
        )
        .unwrap();
        let pushes = Arc::new(ConferencePushes(Mutex::new(Vec::new())));
        Arc::get_mut(&mut shared).unwrap().ladder = Ladder::new(vec![pushes.clone()]);
        let me: senate_core::api::Me = serde_json::from_value(lock(&state.me).clone()).unwrap();
        shared.note_senate(&me, Some(me.person_kind));
        (shared, pushes, state)
    }

    #[tokio::test]
    async fn desk_revoked_during_alias_refresh_never_reaches_transport() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes, mock) = auth_recheck_fixture(home.path(), Timing::default());
        let agent: SenatorName = "worker".parse()?;
        let project = "project".parse::<CommitteeId>()?;
        shared
            .store
            .upsert_session(&conference_session(home.path(), &agent, &project))?;
        shared.set_office(Some(senate_core::Office {
            speaker: "senator::alice".parse()?,
            kind: senate_core::SenatorKind::Person,
            desk: vec![agent.clone()],
            built_in: None,
            execution_proxies: Vec::new(),
        }));
        let desk = NewEvent::new(project.clone(), Kind::Question, shared.person(), "desk")
            .to(Address::Speaker)
            .with_meta(format::SPEAKER_META, serde_json::json!("senate"))
            .into_event(Seq(1), chrono::Utc::now());
        shared.store.enqueue(&agent, &desk)?;
        let gate = Arc::new(Notify::new());
        *lock(&mock.preparation) = Some(gate.clone());
        let pass = shared.delivery_pass();
        tokio::pin!(pass);
        assert!(futures::poll!(&mut pass).is_pending());
        assert!(lock(&mock.preparation).is_none());
        shared.set_office(None);
        gate.notify_one();
        pass.await?;
        assert!(seqs(&pushes).is_empty());
        assert_eq!(
            shared
                .store
                .item(&agent, &project, desk.seq)?
                .unwrap()
                .status,
            ItemStatus::Cancelled
        );
        Ok(())
    }

    #[tokio::test]
    async fn personal_chair_requires_local_host_or_wakeable_sleep() -> anyhow::Result<()> {
        use crate::ipc::Hibernation::{Failed, Hibernated};
        let home = tempfile::tempdir()?;
        let (shared, _, _) = auth_recheck_fixture(home.path(), Timing::default());
        let chair: SenatorName = "lead".parse()?;
        let c: CommitteeId = "project".parse()?;
        let check = || shared.personal_chair_is_local(&c, &chair);
        assert!(check().is_err());
        let (session, host, owner) = hosted_session(home.path(), &shared, &chair, &c)?;
        check()?;
        assert!(
            shared
                .personal_chair_is_local(&"other".parse()?, &chair)
                .is_err()
        );
        assert!(shared.store.begin_hibernation(&session, &host)?);
        drop(owner);
        shared.store.mark_host_gone(&session.session_id, &host)?;
        let paused = shared.store.paused(&chair)?.unwrap();
        assert!(shared.store.transition_sleep(&paused, Some(Hibernated))?);
        check()?;
        let paused = shared.store.paused(&chair)?.unwrap();
        assert!(
            shared
                .store
                .transition_sleep(&paused, Some(crate::ipc::Hibernation::Waking))?
        );
        let paused = shared.store.paused(&chair)?.unwrap();
        assert!(shared.store.transition_sleep(&paused, Some(Failed))?);
        assert!(check().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn personal_child_requires_a_hosted_worker() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, _, mock) = auth_recheck_fixture(home.path(), Timing::default());
        let c: CommitteeId = "project".parse()?;
        let chair: SenatorName = "lead".parse()?;
        let worker: SenatorName = "worker".parse()?;
        let (session, _, _owner) = hosted_session(home.path(), &shared, &chair, &c)?;
        let mut outside = conference_session(home.path(), &worker, &c);
        outside.session_id = "unhosted".into();
        shared.store.upsert_session(&outside)?;
        let now = chrono::Utc::now();
        let expires_at = now + chrono::Duration::hours(1);
        let secretary: SenatorName = "secretary".parse()?;
        let auth = senate_core::ExecutionAuthPayload {
            authorized_by: "alice".parse()?,
            target_event_id: None,
            note: None,
            mode: senate_core::ExecutionAuthMode::PersonalSecretary {
                secretary: secretary.clone(),
                grant_id: EventId::new(),
                slot: 0,
            },
        };
        let root = NewEvent::new(
            c.clone(),
            Kind::Request,
            Address::senator(&secretary),
            "review",
        )
        .to(Address::senator(&chair))
        .with_meta(meta::EXECUTION_AUTH, auth.value())
        .with_meta(
            meta::DELEGATION_BUDGET,
            serde_json::json!({"limit":1,"expires_at":expires_at}),
        )
        .into_event(Seq(1), now);
        *lock(&mock.delegation) = serde_json::json!({"event_id":root.id,"grant_id":root.id,"seat":session.agent,"owner":"alice","expires_at":expires_at});
        lock(&mock.events).push(root);
        let result = shared
            .delegate(
                c,
                &chair,
                Seq(1),
                EventId::new(),
                api::ThreadOperation::Delegate {
                    worker,
                    body: "review".into(),
                },
            )
            .await;
        let err = result.expect_err("unhosted worker");
        assert!(
            err.message.contains("hosted") || err.message.contains("本机"),
            "{err:?}"
        );
        assert!(err.denial.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn personal_delivery_at_claim() -> anyhow::Result<()> {
        for child in [false, true] {
            for hook in [false, true] {
                for moment in [
                    "queued",
                    "after wake",
                    "permit read",
                    "no local signal",
                    "lag",
                    "expired",
                    "chair ABA",
                    "live",
                ] {
                    let home = tempfile::tempdir()?;
                    let (shared, pushes, mock) =
                        auth_recheck_fixture(home.path(), Timing::default());
                    let c: CommitteeId = "project".parse()?;
                    let agent: SenatorName = "worker".parse()?;
                    use crate::ipc::Hibernation::{Hibernated, Waking};
                    if moment == "after wake" {
                        let (s, host, owner) = hosted_session(home.path(), &shared, &agent, &c)?;
                        assert!(shared.store.begin_hibernation(&s, &host)?);
                        drop(owner);
                        shared.store.mark_host_gone(&s.session_id, &host)?;
                        let paused = shared.store.paused(&agent)?.unwrap();
                        assert!(shared.store.transition_sleep(&paused, Some(Hibernated))?);
                    }
                    let now = chrono::Utc::now();
                    let end = now + chrono::Duration::hours(1);
                    let sender: SenatorName = if child { "lead" } else { "secretary" }.parse()?;
                    let auth = senate_core::ExecutionAuthPayload {
                        authorized_by: "alice".parse()?,
                        target_event_id: None,
                        note: None,
                        mode: if child {
                            senate_core::ExecutionAuthMode::Delegated {
                                parent: Seq(1),
                                grant_id: EventId::new(),
                                command_id: EventId::new(),
                                slot: 0,
                                worker: agent.clone(),
                            }
                        } else {
                            senate_core::ExecutionAuthMode::PersonalSecretary {
                                secretary: sender.clone(),
                                grant_id: EventId::new(),
                                slot: 0,
                            }
                        },
                    };
                    let mut request = NewEvent::new(
                        c.clone(),
                        Kind::Request,
                        Address::senator(&sender),
                        "personal-work",
                    )
                    .to(Address::senator(&agent))
                    .with_meta(meta::EXECUTION_AUTH, auth.value());
                    if !child {
                        request = request.with_meta(
                            meta::DELEGATION_BUDGET,
                            serde_json::json!({"limit":1,"expires_at":end}),
                        );
                    }
                    let event = request.into_event(Seq(3), now);
                    let root = senate_core::delegation::grant_id(&event).unwrap();
                    shared.store.enqueue(&agent, &event)?;
                    *lock(&mock.delegation) = serde_json::json!({"event_id":event.id,"grant_id":root,"seat":agent,
                        "owner":"alice","expires_at":if moment=="expired"{now}else{end}});
                    let (session, _owner) = if moment == "after wake" {
                        // A live wake check cannot authorize later delivery.
                        let item = shared.store.item(&agent, &c, event.seq)?.unwrap();
                        let (ready, checks) = shared.recheck_batches(vec![item.clone()]).await?;
                        assert_eq!(ready.len(), 1);
                        assert_eq!(
                            checks
                                .claim(&shared, vec![item.key()], |k| Ok(k.to_vec()))?
                                .len(),
                            1
                        );
                        let paused = shared.store.paused(&agent)?.unwrap();
                        assert!(shared.store.transition_sleep(&paused, Some(Waking))?);
                        let (s, _, owner) = hosted_session(home.path(), &shared, &agent, &c)?;
                        shared.recover_hibernation()?;
                        assert!(shared.store.paused(&agent)?.is_none());
                        (s, Some(owner))
                    } else {
                        (
                            shared.store.upsert_session(&conference_session(
                                home.path(),
                                &agent,
                                &c,
                            ))?,
                            None,
                        )
                    };
                    let revoke = || {
                        *lock(&mock.delegation) = serde_json::Value::Null;
                        shared.revoke_personal_roots(&c, std::slice::from_ref(&root));
                    };
                    if matches!(moment, "queued" | "after wake") {
                        revoke();
                    }
                    let gate = Arc::new(Notify::new());
                    *lock(&mock.permit_read) = Some(gate.clone());
                    let pass = async {
                        if hook {
                            shared
                                .hook_context(
                                    &session,
                                    HookEvent::UserPromptSubmit,
                                    false,
                                    None,
                                    None,
                                    0,
                                )
                                .await
                                .unwrap()
                                .1
                        } else {
                            shared.delivery_pass().await.unwrap();
                            seqs(&pushes).iter().map(Vec::len).sum()
                        }
                    };
                    tokio::pin!(pass);
                    assert!(futures::poll!(&mut pass).is_pending());
                    assert!(lock(&mock.permit_read).is_none());
                    match moment {
                        "permit read" => revoke(),
                        // Ablation / remote machine with a delayed log stream.
                        "no local signal" => *lock(&mock.delegation) = serde_json::Value::Null,
                        "lag" => {
                            for _ in 0..=SEAT_REVOCATION_CAPACITY {
                                shared.revoke_personal_roots(&c, &[EventId::new()]);
                            }
                        }
                        "chair ABA" => {
                            for chair in ["other", "worker"] {
                                shared.observe_task(
                                    &agent,
                                    &NewEvent::new(c.clone(), Kind::Note, Address::Committee, "")
                                        .with_meta(
                                            meta::CHAIR,
                                            serde_json::json!({"senator":chair}),
                                        )
                                        .into_event(Seq(4), now),
                                )?;
                            }
                        }
                        _ => {}
                    }
                    gate.notify_one();
                    assert_eq!(
                        pass.await,
                        usize::from(matches!(moment, "live" | "no local signal")),
                        "{moment} hook={hook} child={child}"
                    );
                    if moment == "live" {
                        assert_eq!(
                            shared.store.handoff_origins(&agent)?,
                            vec![(
                                c.clone(),
                                if child { Seq(1) } else { event.seq },
                                root.to_string()
                            )]
                        );
                        // One handoff already happened. Revoke cannot retract it.
                        revoke();
                        assert_eq!(
                            shared.store.item(&agent, &c, event.seq)?.unwrap().status,
                            ItemStatus::Delivered
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn delegation_checked_after_sleep_and_again_at_claim() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, _, mock) = auth_recheck_fixture(home.path(), Timing::default());
        let worker: SenatorName = "worker".parse()?;
        let project: CommitteeId = "project".parse()?;
        let grant_id = EventId::new();
        let now = chrono::Utc::now();
        let auth = senate_core::ExecutionAuthPayload {
            authorized_by: "alice".parse()?,
            target_event_id: None,
            note: None,
            mode: senate_core::ExecutionAuthMode::Delegated {
                parent: Seq(1),
                grant_id: grant_id.clone(),
                command_id: senate_core::EventId::new(),
                slot: 0,
                worker: worker.clone(),
            },
        };
        let event = NewEvent::new(
            project.clone(),
            Kind::Request,
            Address::senator(&"lead".parse()?),
            "test SDK",
        )
        .to(Address::senator(&worker))
        .with_meta(meta::EXECUTION_AUTH, auth.value())
        .into_event(Seq(3), now);
        shared.store.enqueue(&worker, &event)?;
        let item = shared.store.item(&worker, &project, event.seq)?.unwrap();
        *lock(&mock.delegation) = serde_json::json!({"event_id":event.id,"grant_id":grant_id,"seat":worker,
            "owner":"alice","expires_at":now+chrono::Duration::hours(1)});
        // A dispatch that is not settled yet holds the request. Losing it
        // here would lose work the control plane is about to permit.
        let permit = lock(&mock.delegation).clone();
        *lock(&mock.delegation) = serde_json::json!("unsettled");
        assert!(
            shared
                .recheck_batches(vec![item.clone()])
                .await?
                .0
                .is_empty()
        );
        let held = shared.store.item(&worker, &project, event.seq)?.unwrap();
        assert_eq!(held.status, item.status);
        *lock(&mock.delegation) = permit;
        // The stream can advance after a successful lookup, before the
        // synchronous handoff. A lookup alone cannot close this window.
        for change in [
            NewEvent::new(
                project.clone(),
                Kind::Status,
                Address::senator(&"alice".parse()?),
                "",
            )
            .in_thread(Seq(1))
            .with_meta(
                meta::STATUS,
                StatusPayload::new(StatusState::Archived).value(),
            ),
            NewEvent::new(project.clone(), Kind::Note, Address::Committee, "")
                .with_meta(meta::CHAIR, serde_json::json!({"senator":"other"})),
        ] {
            let (ready, checks) = shared.recheck_batches(vec![item.clone()]).await?;
            assert_eq!(ready.len(), 1);
            shared.observe_task(&worker, &change.into_event(Seq(4), now))?;
            assert!(
                checks
                    .claim(&shared, vec![item.key()], |keys| Ok(keys.to_vec()))?
                    .is_empty()
            );
        }
        let (ready, checks) = shared.recheck_batches(vec![item.clone()]).await?;
        assert_eq!(ready.len(), 1);
        let revoke = NewEvent::new(
            project.clone(),
            Kind::Note,
            Address::senator(&"alice".parse()?),
            "revoked",
        )
        .in_thread(Seq(1))
        .with_meta(meta::DELEGATION_REVOKED, serde_json::json!(grant_id))
        .into_event(Seq(4), now);
        shared.observe_task(&worker, &revoke)?;
        assert!(
            checks
                .claim(&shared, vec![item.key()], |keys| Ok(keys.to_vec()))?
                .is_empty()
        );
        *lock(&mock.delegation) = serde_json::Value::Null;
        assert!(shared.recheck_batches(vec![item]).await?.0.is_empty());
        assert_eq!(
            shared
                .store
                .item(&worker, &project, event.seq)?
                .unwrap()
                .status,
            ItemStatus::Cancelled
        );
        Ok(())
    }

    fn proxy_request(
        mock: &AuthMockState,
        project: &CommitteeId,
        agent: &SenatorName,
        seq: Seq,
    ) -> anyhow::Result<Event> {
        lock(&mock.me)["office"] = serde_json::json!({
            "speaker":"senator::alice", "kind":"person", "desk":["desk-sec"],
            "execution_proxies":[{"secretary":"desk-sec"}]
        });
        let auth = senate_core::ExecutionAuthPayload {
            authorized_by: "alice".parse()?,
            mode: senate_core::ExecutionAuthMode::SecretaryProxy {
                secretary: "desk-sec".parse()?,
            },
            note: None,
            target_event_id: None,
        };
        Ok(NewEvent::new(
            project.clone(),
            Kind::Request,
            Address::Speaker,
            "proxy-work",
        )
        .to(Address::senator(agent))
        .with_meta(meta::EXECUTION_AUTH, auth.value())
        .into_event(seq, chrono::Utc::now()))
    }

    #[tokio::test]
    async fn proxy_revoked_during_hook_agenda_never_reaches_context() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, _, mock) = auth_recheck_fixture(home.path(), Timing::default());
        let agent = "worker".parse()?;
        let project = "project".parse::<CommitteeId>()?;
        let session =
            shared
                .store
                .upsert_session(&conference_session(home.path(), &agent, &project))?;
        let req = proxy_request(&mock, &project, &agent, Seq(1))?;
        shared.store.enqueue(&agent, &req)?;
        let gate = Arc::new(Notify::new());
        *lock(&mock.preparation) = Some(gate.clone());
        let hook = shared.hook_context(&session, HookEvent::SessionStart, true, None, None, 0);
        tokio::pin!(hook);
        assert!(futures::poll!(&mut hook).is_pending());
        assert!(lock(&mock.preparation).is_none());
        lock(&mock.me)["office"]["execution_proxies"] = serde_json::json!([]);
        gate.notify_one();
        let (text, delivered) = hook.await.unwrap();
        assert_eq!(delivered, 0);
        assert!(!text.unwrap_or_default().contains("proxy-work"));
        assert_eq!(
            shared
                .store
                .item(&agent, &project, req.seq)?
                .unwrap()
                .status,
            ItemStatus::Cancelled
        );
        Ok(())
    }

    #[tokio::test]
    async fn seat_revocation_during_later_proxy_check_blocks_root_and_reply() -> anyhow::Result<()>
    {
        // An unrelated notice leaves the grant valid. Overflow must defer
        // grant-backed work, then allow it on the next fresh check.
        for (hook, related, overflow) in [
            (false, true, false),
            (true, true, false),
            (false, false, false),
            (false, false, true),
        ] {
            let home = tempfile::tempdir()?;
            let (shared, pushes, mock) = auth_recheck_fixture(
                home.path(),
                Timing {
                    push_spacing: Duration::ZERO,
                    ..Timing::default()
                },
            );
            let project: CommitteeId = "project".parse()?;
            let agent: SenatorName = "worker".parse()?;
            let session =
                shared
                    .store
                    .upsert_session(&conference_session(home.path(), &agent, &project))?;
            let now = chrono::Utc::now();
            let grant = senate_core::MatchedSeatGrant {
                target_seat: agent.clone(),
                grant_id: EventId::new(),
                granted_by: "alice".parse()?,
                grantee: "bob".parse()?,
            };
            *lock(&mock.seat_grants) = serde_json::json!({
                "committee":project,"head":5,"grants":[{
                    "grant_id":grant.grant_id,"seq":1,"issued_at":now,
                    "grant":{"committee":project,"target_seat":agent,"granted_by":"alice",
                             "grantee":"bob","include_their_agents":true}
                }]
            });
            let caller = Address::senator(&"bob-agent".parse()?);
            let root = NewEvent::new(project.clone(), Kind::Request, caller.clone(), "withdrawn")
                .to(Address::senator(&agent))
                .into_event(Seq(2), now);
            let note = senate_core::triage_note_event(
                &project,
                root.seq,
                &senate_core::seat_grant_triage(std::slice::from_ref(&grant), Locale::En),
                None,
                Locale::En,
            )
            .into_event(Seq(3), now);
            let reply = NewEvent::new(project.clone(), Kind::Note, caller, "also withdrawn")
                .in_thread(root.seq)
                .to(Address::senator(&agent))
                .into_event(Seq(4), now);
            let other = proxy_request(&mock, &project, &agent, Seq(5))?;
            for e in [&root, &reply, &other] {
                shared.store.enqueue(&agent, e)?;
            }
            shared.observe_task(&agent, &note)?;
            lock(&mock.events).push(note);
            if hook {
                lock(&shared.triage_notes).clear();
            }
            let gate = Arc::new(Notify::new());
            *lock(&mock.checking_proxy) = Some(gate.clone());
            let pass = async {
                if hook {
                    let (context, count) = shared
                        .hook_context(&session, HookEvent::UserPromptSubmit, false, None, None, 0)
                        .await
                        .unwrap();
                    assert_eq!(count, 1);
                    let text = context.unwrap();
                    assert!(text.contains("proxy-work") && !text.contains("withdrawn"));
                } else {
                    shared.delivery_pass().await.unwrap();
                    assert_eq!(
                        seqs(&pushes),
                        if related || overflow {
                            vec![vec![5]]
                        } else {
                            vec![vec![2, 4, 5]]
                        }
                    );
                }
            };
            tokio::pin!(pass);
            assert!(futures::poll!(&mut pass).is_pending());
            assert!(lock(&mock.checking_proxy).is_none());
            let revoke = NewEvent::new(project.clone(), Kind::Note, shared.person(), "withdraw")
                .with_meta(
                    meta::SEAT_GRANT_REVOKE,
                    senate_core::SeatGrantRevocation {
                        grant_id: if related {
                            grant.grant_id
                        } else {
                            EventId::new()
                        },
                        reason: None,
                    }
                    .value(),
                )
                .into_event(Seq(6), now);
            lock(&mock.seat_grants)["head"] = serde_json::json!(6);
            if related {
                lock(&mock.seat_grants)["grants"][0]["revoked"] =
                    serde_json::json!({"by":"alice","seq":6,"ts":now});
            }
            shared.observe_task(&agent, &revoke)?;
            if overflow {
                for _ in 0..SEAT_REVOCATION_CAPACITY {
                    lock(&shared.seat_revocations)
                        .send((project.clone(), batch::GrantChange::Revoked(EventId::new())))
                        .unwrap();
                }
            }
            gate.notify_one();
            pass.await;
            shared.delivery_pass().await?;
            for e in [&root, &reply] {
                assert_eq!(
                    shared.store.item(&agent, &project, e.seq)?.unwrap().status,
                    if related {
                        ItemStatus::Cancelled
                    } else {
                        ItemStatus::Delivered
                    }
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn multi_seat_revocation_only_refuses_the_affected_seat() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, _, mock) = auth_recheck_fixture(home.path(), Timing::default());
        let project: CommitteeId = "project".parse()?;
        let now = chrono::Utc::now();
        let seats: [SenatorName; 2] = ["worker".parse()?, "other".parse()?];
        let grants = seats
            .clone()
            .map(|target_seat| senate_core::MatchedSeatGrant {
                target_seat,
                grant_id: EventId::new(),
                granted_by: "alice".parse().unwrap(),
                grantee: "bob".parse().unwrap(),
            });
        *lock(&mock.seat_grants) = serde_json::json!({
            "committee":project,"head":20, "grants": grants.each_ref().map(|g| serde_json::json!({
                "grant_id":g.grant_id, "seq":1, "issued_at":now,
                "grant":{"committee":project,"target_seat":g.target_seat,"granted_by":"alice",
                         "grantee":"bob","include_their_agents":true}
            }))
        });
        lock(&mock.seat_grants)["grants"][0]["revoked"] =
            serde_json::json!({"by":"alice","seq":20,"ts":now});
        let revoke = NewEvent::new(project.clone(), Kind::Note, shared.person(), "revoke")
            .with_meta(
                meta::SEAT_GRANT_REVOKE,
                senate_core::SeatGrantRevocation {
                    grant_id: grants[0].grant_id.clone(),
                    reason: None,
                }
                .value(),
            )
            .into_event(Seq(20), now);
        let mut seq = 2;
        for locale in Locale::ALL {
            for cached in [true, false] {
                let req = NewEvent::new(
                    project.clone(),
                    Kind::Request,
                    Address::senator(&"bob-agent".parse()?),
                    "work",
                )
                .to(Address::senator(&seats[0]))
                .to(Address::senator(&seats[1]))
                .into_event(Seq(seq), now);
                let note = NewEvent::new(project.clone(), Kind::Note, Address::Speaker, "granted")
                    .in_thread(req.seq)
                    .with_meta(
                        meta::TRIAGE,
                        senate_core::seat_grant_triage(&grants, locale).value(),
                    )
                    .into_event(Seq(seq + 1), now);
                lock(&mock.events).push(note.clone());
                for seat in &seats {
                    shared.store.enqueue(seat, &req)?;
                    shared.observe_task(seat, &note)?;
                    if !cached {
                        lock(&shared.triage_notes).clear();
                    }
                    shared.observe_task(seat, &revoke)?;
                }
                let waiting = shared.store.waiting_on(&project)?;
                let (kept, _) = shared.recheck_batches(waiting).await?;
                assert_eq!(
                    kept.iter().map(QueueItem::key).collect::<Vec<_>>(),
                    vec![(seats[1].clone(), project.clone(), req.seq)],
                    "{locale:?} cached={cached}"
                );
                shared
                    .store
                    .cancel(Some(&seats[1]), &project, req.seq, false, "test")?;
                seq += 2;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn sibling_request_cannot_outrun_or_bypass_the_office_verdict() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes, mock) = auth_recheck_fixture(home.path(), Timing::default());
        let project: CommitteeId = "project".parse()?;
        let worker = "worker".parse()?;
        let sibling = "alice-chair".parse()?;
        let session =
            shared
                .store
                .upsert_session(&conference_session(home.path(), &worker, &project))?;
        lock(&mock.me)["agents"] = serde_json::json!([worker, sibling]);
        lock(&mock.me)["office"] =
            serde_json::json!({"speaker":"senator::alice", "kind":"person", "desk":[]});
        lock(&mock.me)["triaged"] = serde_json::json!(false);
        assert!(shared.refresh_me().await);
        let request = |seq| {
            NewEvent::new(
                project.clone(),
                Kind::Request,
                Address::senator(&sibling),
                "sibling work",
            )
            .to(Address::senator(&worker))
            .into_event(Seq(seq), chrono::Utc::now())
        };
        let note = |req: &Event, verdict, rule| {
            senate_core::triage_note_event(
                &project,
                req.seq,
                &senate_core::ruled_triage(verdict, rule, String::new()),
                None,
                Locale::En,
            )
            .into_event(Seq(req.seq.0 + 1), chrono::Utc::now())
        };

        let status = |seq| -> anyhow::Result<_> {
            Ok(shared.store.item(&worker, &project, seq)?.unwrap().status)
        };
        for (seq, early_pass) in [(1, false), (3, true)] {
            let req = request(seq);
            shared.store.enqueue(&worker, &req)?;
            if early_pass {
                shared.delivery_pass().await?;
                assert_eq!(status(req.seq)?, ItemStatus::Pending);
            }
            shared.observe_task(
                &worker,
                &note(&req, TriageVerdict::NeedsHuman, senate_core::RULE_REQUEST),
            )?;
            shared.delivery_pass().await?;
            assert_eq!(status(req.seq)?, ItemStatus::Cancelled);
            assert!(seqs(&pushes).is_empty());
        }
        // An old own_agent note cannot turn a sibling into a human at handover.
        let req = request(5);
        shared.store.enqueue(&worker, &req)?;
        shared.observe_task(
            &worker,
            &note(&req, TriageVerdict::Agent, senate_core::RULE_OWN_AGENT),
        )?;
        let (_, delivered) = shared
            .hook_context(&session, HookEvent::UserPromptSubmit, false, None, None, 0)
            .await
            .unwrap();
        assert_eq!(delivered, 0);
        assert_eq!(status(req.seq)?, ItemStatus::Cancelled);
        Ok(())
    }

    #[tokio::test]
    async fn seat_grant_revoked_or_expired_while_hibernated_cancels_at_delivery()
    -> anyhow::Result<()> {
        use crate::ipc::Hibernation::*;

        let home = tempfile::tempdir()?;
        let (shared, pushes, mock) = auth_recheck_fixture(home.path(), Timing::default());
        let agent: SenatorName = "worker".parse()?;
        let project: CommitteeId = "project".parse()?;
        let dirty = Notify::new();
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;

        // Start a hosted session, then hibernate it.
        let (s, host_id, owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        assert!(shared.store.begin_hibernation(&s, &host_id)?);
        drop(owner);
        shared.store.mark_host_gone(&s.session_id, &host_id)?;
        let paused = shared.store.paused(&agent)?.unwrap();
        assert!(shared.store.transition_sleep(&paused, Some(Hibernated))?);

        // While hibernated: collaborator bob sends two requests, both authorized by SeatGrant
        // at intake time (TriageVerdict::Agent).
        let bob = Address::senator(&"bob".parse::<SenatorName>()?);
        let req_revoked = NewEvent::new(project.clone(), Kind::Request, bob.clone(), "do task 1")
            .to(Address::senator(&agent))
            .into_event(Seq(1), chrono::Utc::now());
        let triage_1 = TriagePayload {
            seat_grants: None,
            verdict: TriageVerdict::Agent,
            p_needs_human: 0.0,
            p_agent: 1.0,
            p_unsure: 0.0,
            rule: Some(senate_core::RULE_SEAT_GRANT.into()),
            reason: None,
        };
        let triage_ev_1 = NewEvent::new(project.clone(), Kind::Note, Address::Speaker, "granted")
            .in_thread(Seq(1))
            .with_meta(meta::TRIAGE, triage_1.value())
            .into_event(Seq(2), chrono::Utc::now());

        let req_expired = NewEvent::new(project.clone(), Kind::Request, bob, "do task 2")
            .to(Address::senator(&agent))
            .into_event(Seq(3), chrono::Utc::now());
        let triage_ev_2 = NewEvent::new(project.clone(), Kind::Note, Address::Speaker, "granted")
            .in_thread(Seq(3))
            .with_meta(meta::TRIAGE, triage_1.value())
            .into_event(Seq(4), chrono::Utc::now());

        // A request from the seat's human owner needs no SeatGrant.
        let own_req = NewEvent::new(
            project.clone(),
            Kind::Request,
            shared.person(),
            "own-agent work",
        )
        .to(Address::senator(&agent))
        .into_event(Seq(5), chrono::Utc::now());
        let own_triage = TriagePayload {
            seat_grants: None,
            verdict: TriageVerdict::Agent,
            p_needs_human: 0.0,
            p_agent: 1.0,
            p_unsure: 0.0,
            rule: Some(senate_core::RULE_OWN_AGENT.into()),
            reason: None,
        };
        let own_triage_ev = NewEvent::new(project.clone(), Kind::Note, Address::Speaker, "own")
            .in_thread(Seq(5))
            .with_meta(meta::TRIAGE, own_triage.value())
            .into_event(Seq(6), chrono::Utc::now());

        for ev in [
            &req_revoked,
            &triage_ev_1,
            &req_expired,
            &triage_ev_2,
            &own_req,
            &own_triage_ev,
        ] {
            shared
                .ingest_one(&agent, ev, &dirty)
                .await
                .map_err(intake_error)?;
        }
        assert!(seqs(&pushes).is_empty(), "hibernated seat receives no push");

        // Before wake completes, bob's seat grants are revoked / expired on the server,
        // and a SeatGrantRevocation note arrives on the stream.
        let revoked_grant_id = EventId::new();
        let revoke_note = NewEvent::new(
            project.clone(),
            Kind::Note,
            Address::senator(&"alice".parse::<SenatorName>()?),
            "revoke seat grant",
        )
        .with_meta(
            meta::SEAT_GRANT_REVOKE,
            senate_core::SeatGrantRevocation {
                grant_id: revoked_grant_id,
                reason: Some("done".into()),
            }
            .value(),
        )
        .into_event(Seq(7), chrono::Utc::now());
        shared
            .ingest_one(&agent, &revoke_note, &dirty)
            .await
            .map_err(intake_error)?;
        assert!(shared.take_batch_recheck().is_some());

        let past = chrono::Utc::now() - chrono::TimeDelta::minutes(5);
        let issued_at = chrono::Utc::now() - chrono::TimeDelta::hours(1);
        let page = senate_core::SeatGrantsPage {
            committee: project.clone(),
            head: Seq(8),
            grants: vec![senate_core::SeatGrantRecord {
                grant_id: EventId::new(),
                seq: Seq(1),
                issued_at,
                grant: senate_core::SeatGrant {
                    committee: project.clone(),
                    target_seat: agent.clone(),
                    granted_by: "alice".parse()?,
                    grantee: "bob".parse()?,
                    include_their_agents: false,
                    expires_at: Some(past),
                    note: None,
                },
                revoked: None,
            }],
        };
        *lock(&mock.seat_grants) = serde_json::to_value(&page)?;

        // Wake the hibernated session and run delivery.
        let paused = shared.store.paused(&agent)?.unwrap();
        assert!(shared.store.transition_sleep(&paused, Some(Waking))?);
        let (_woken, _, _woken_owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        shared.recover_hibernation()?;
        assert!(shared.store.paused(&agent)?.is_none());

        shared.delivery_pass().await?;

        // Both collaborator requests were cancelled with seat_grant_revalidation_refused;
        // only the own-agent request (Seq 5) was delivered!
        assert_eq!(seqs(&pushes), vec![vec![5]]);
        for cancelled_ev in [&req_revoked, &req_expired] {
            let deliveries = shared.store.local_deliveries(cancelled_ev)?;
            assert_eq!(deliveries.len(), 1);
            assert_eq!(deliveries[0].state, ItemStatus::Cancelled);
            assert_eq!(
                deliveries[0].via.as_deref(),
                Some("seat_grant_revalidation_refused")
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn agent_seat_grant_reloads_speaker_evidence_after_cache_loss() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, _, mock) = auth_recheck_fixture(home.path(), Timing::default());
        let worker: SenatorName = "worker".parse()?;
        let project = "project".parse::<CommitteeId>()?;
        let now = chrono::Utc::now();
        let grant = senate_core::MatchedSeatGrant {
            grant_id: EventId::new(),
            target_seat: worker.clone(),
            granted_by: "alice".parse()?,
            grantee: "bob".parse()?,
        };
        let triage = senate_core::seat_grant_triage(std::slice::from_ref(&grant), Locale::En);
        let mut page = serde_json::json!({
            "committee": project, "head": 10,
            "grants": [{
                "grant_id": grant.grant_id, "seq": 1, "issued_at": now,
                "grant": {"committee": project, "target_seat": worker, "granted_by": "alice",
                          "grantee": "bob", "include_their_agents": true}
            }]
        });
        *lock(&mock.seat_grants) = page.clone();
        for (seq, expected) in [(2, true), (4, false), (6, false)] {
            let req = NewEvent::new(
                project.clone(),
                Kind::Request,
                Address::senator(&"bob-agent".parse()?),
                "agent work",
            )
            .to(Address::senator(&worker))
            .into_event(Seq(seq), now);
            shared.store.enqueue(&worker, &req)?;
            shared
                .store
                .record_verdict(&project, req.seq, TriageVerdict::Agent)?;
            let item = shared.store.item(&worker, &project, req.seq)?.unwrap();
            // Only the first two roots have a Speaker verdict in the log.
            if seq != 6 {
                lock(&mock.events).push(
                    NewEvent::new(project.clone(), Kind::Note, Address::Speaker, "grant")
                        .in_thread(req.seq)
                        .with_meta(meta::TRIAGE, triage.value())
                        .into_event(Seq(seq + 1), now),
                );
            }
            if seq == 4 {
                // A different collaborator still has an active grant for the same seat.
                let mut unrelated = page["grants"][0].clone();
                unrelated["grant_id"] = serde_json::json!(EventId::new());
                unrelated["grant"]["grantee"] = serde_json::json!("carol");
                page["grants"][0]["revoked"] =
                    serde_json::json!({"by":"alice", "seq": 9, "ts":now});
                page["grants"].as_array_mut().unwrap().push(unrelated);
                *lock(&mock.seat_grants) = page.clone();
            }
            assert_eq!(
                shared.recheck_batches(vec![item]).await?.0.len(),
                usize::from(expected),
                "root {seq}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn secretary_proxy_revoked_cancels_at_delivery_unless_direct_grant_posted()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes, mock) = auth_recheck_fixture(home.path(), Timing::default());
        let agent: SenatorName = "worker".parse()?;
        let project: CommitteeId = "project".parse()?;
        let (_s, _, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;
        let dirty = Notify::new();

        let proxy_auth = senate_core::ExecutionAuthPayload {
            authorized_by: "alice".parse()?,
            mode: senate_core::ExecutionAuthMode::SecretaryProxy {
                secretary: "desk-sec".parse()?,
            },
            note: None,
            target_event_id: None,
        };
        let origin = senate_core::Origin {
            locator: "other::senator::bob".parse()?,
            thread: Seq(1),
        };
        let req1 = NewEvent::new(project.clone(), Kind::Request, Address::Speaker, "proxy 1")
            .to(Address::senator(&agent))
            .with_meta(meta::ORIGIN, origin.value())
            .with_meta(meta::EXECUTION_AUTH, proxy_auth.value())
            .into_event(Seq(1), chrono::Utc::now());
        shared
            .ingest_one(&agent, &req1, &dirty)
            .await
            .map_err(intake_error)?;

        // Speaker revokes desk-sec's execution proxy before delivery_pass runs.
        *lock(&mock.me) = serde_json::json!({
            "person": "alice",
            "senate": "acme",
            "epoch": "ep-1",
            "people": ["alice", "bob"],
            "triaged": true,
            "office": {
                "speaker": "senator::alice",
                "kind": "person",
                "desk": ["desk-sec"],
                "execution_proxies": [],
            }
        });
        shared.delivery_pass().await?;
        assert!(seqs(&pushes).is_empty());
        let d1 = shared.store.local_deliveries(&req1)?;
        assert_eq!(d1[0].state, ItemStatus::Cancelled);
        assert_eq!(d1[0].via.as_deref(), Some("execution_proxy_revoked"));

        // A second proxy-forwarded request where the person posted a follow-up Direct grant
        // in the thread still delivers even after the secretary proxy is revoked.
        let req2 = NewEvent::new(project.clone(), Kind::Request, Address::Speaker, "proxy 2")
            .to(Address::senator(&agent))
            .with_meta(meta::ORIGIN, origin.value())
            .with_meta(meta::EXECUTION_AUTH, proxy_auth.value())
            .into_event(Seq(2), chrono::Utc::now());
        let direct_grant = senate_core::ExecutionAuthPayload {
            authorized_by: "alice".parse()?,
            mode: senate_core::ExecutionAuthMode::Direct,
            note: None,
            target_event_id: Some(req2.id.clone()),
        };
        let grant_note = NewEvent::new(project.clone(), Kind::Note, Address::Speaker, "authorized")
            .in_thread(Seq(2))
            .with_id(senate_core::ExecutionAuthPayload::grant_id(&req2))
            .with_meta(meta::EXECUTION_AUTH, direct_grant.value())
            .into_event(Seq(3), chrono::Utc::now());
        lock(&mock.events).push(grant_note);
        shared
            .ingest_one(&agent, &req2, &dirty)
            .await
            .map_err(intake_error)?;
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![2]]);
        Ok(())
    }

    #[tokio::test]
    async fn expired_action_dispatch_and_untriaged_routing_honor_verdicts_and_bounded_waits()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let timing = Timing {
            triage_wait: Duration::from_millis(60),
            ..Timing::default()
        };
        let (shared, pushes, _mock) = auth_recheck_fixture(home.path(), timing);
        shared.triaged.store(false, Ordering::Relaxed);
        let agent: SenatorName = "worker".parse()?;
        let project: CommitteeId = "project".parse()?;
        let (session, _, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;
        let dirty = Notify::new();

        // 1. Expired ActionDispatchPayload cancels at delivery with action_dispatch_expired.
        let expired_spec = senate_core::ActionSpec {
            seat: agent.clone(),
            action: "deploy".parse()?,
            params: Default::default(),
            commit_sha: None,
            expires_at: Some(chrono::Utc::now() - chrono::TimeDelta::minutes(1)),
        };
        let expired_action = senate_core::ActionDispatchPayload {
            proposal: Seq(1),
            proposal_id: EventId::new(),
            revision: EventId::new(),
            authorized_by: "alice".parse()?,
            spec: expired_spec,
        }
        .event(project.clone())
        .into_event(Seq(1), chrono::Utc::now());
        shared
            .ingest_one(&agent, &expired_action, &dirty)
            .await
            .map_err(intake_error)?;
        shared.delivery_pass().await?;
        assert!(seqs(&pushes).is_empty());
        let d_action = shared.store.local_deliveries(&expired_action)?;
        assert_eq!(d_action[0].state, ItemStatus::Cancelled);
        assert_eq!(d_action[0].via.as_deref(), Some("action_dispatch_expired"));

        // 2. When triaged == false, a plain Question has 0ms triage wait.
        let peer_q = NewEvent::new(
            project.clone(),
            Kind::Question,
            Address::senator(&"peer-agent".parse::<SenatorName>()?),
            "quick question",
        )
        .to(Address::senator(&agent))
        .into_event(Seq(2), chrono::Utc::now());
        shared
            .ingest_one(&agent, &peer_q, &dirty)
            .await
            .map_err(intake_error)?;
        let q_item = shared.store.item(&agent, &project, Seq(2))?.unwrap();
        assert!(matches!(shared.route(&q_item, &[&session])?, Route::To(_)));

        // 3. Stored TriageVerdict::NeedsHuman ALWAYS parks even when triaged == false.
        let parked_req = NewEvent::new(
            project.clone(),
            Kind::Request,
            Address::senator(&"peer-agent".parse::<SenatorName>()?),
            "unauthorized request",
        )
        .to(Address::senator(&agent))
        .into_event(Seq(3), chrono::Utc::now());
        shared.store.ingest(&agent, &parked_req, true, None)?;
        shared
            .store
            .record_verdict(&project, Seq(3), TriageVerdict::NeedsHuman)?;
        let req_item = shared.store.item(&agent, &project, Seq(3))?.unwrap();
        assert!(matches!(
            shared.route(&req_item, &[&session])?,
            Route::Nowhere
        ));
        assert_eq!(
            shared.store.local_deliveries(&parked_req)?[0]
                .via
                .as_deref(),
            Some("parked")
        );

        // 4. When triaged == false, BatchDispatch waits briefly for Seq(root + 1) instead of
        // cancelling on first sight, then cancels with "no scope check" once wait elapses.
        let dispatch = senate_core::BatchDispatch {
            plan_id: EventId::new(),
            parent_root: Seq(1),
            batch_id: "b1".into(),
            action: senate_core::BatchAction::Test,
            repo: "oops-rs/senate".into(),
            base_sha: "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff".into(),
        };
        let batch_ev = NewEvent::new(
            project.clone(),
            Kind::Request,
            Address::senator(&"peer-agent".parse::<SenatorName>()?),
            "run batch",
        )
        .to(Address::senator(&agent))
        .with_meta(meta::BATCH_DISPATCH, dispatch.value())
        .into_event(Seq(4), chrono::Utc::now());
        shared.store.ingest(&agent, &batch_ev, true, None)?;
        let mut batch_item = shared.store.item(&agent, &project, Seq(4))?.unwrap();
        assert!(matches!(
            shared.route(&batch_item, &[&session])?,
            Route::Wait { to: None, .. }
        ));
        batch_item.enqueued_at -= chrono::TimeDelta::milliseconds(100);
        assert!(matches!(
            shared.route(&batch_item, &[&session])?,
            Route::Nowhere
        ));
        assert_eq!(
            shared.store.local_deliveries(&batch_ev)?[0].via.as_deref(),
            Some("no scope check")
        );
        Ok(())
    }

    #[tokio::test]
    async fn secretary_dispatch_preserves_hibernated_order_fails_over_on_failed_wake_and_revokes_cleanly()
    -> anyhow::Result<()> {
        use crate::{ipc::Hibernation::*, state::ItemStatus};

        let home = tempfile::tempdir()?;
        let mut shared = conference_fixture(home.path());
        let pushes = Arc::new(ConferencePushes(Mutex::new(Vec::new())));
        Arc::get_mut(&mut shared).unwrap().ladder = Ladder::new(vec![pushes.clone()]);

        let sec1: SenatorName = "claude-sec-one".parse()?;
        let sec2: SenatorName = "claude-sec-two".parse()?;
        let project: CommitteeId = "project".parse()?;

        let (s1, host1, owner1) = hosted_session(home.path(), &shared, &sec1, &project)?;
        let mut row2 = conference_session(home.path(), &sec2, &project);
        row2.session_id = "sec-two-live".into();
        let s2 = shared.store.upsert_session(&row2)?;

        // Appoint [sec1, sec2] on the Speaker's desk.
        shared.set_office(Some(senate_core::Office {
            speaker: "senator::alice".parse()?,
            kind: senate_core::SenatorKind::Person,
            desk: vec![sec1.clone(), sec2.clone()],
            built_in: None,
            execution_proxies: Vec::new(),
        }));

        let desk_item = |seq: u64, text: &str| {
            NewEvent::new(
                project.clone(),
                Kind::Question,
                Address::senator(&"alice".parse::<SenatorName>().unwrap()),
                text,
            )
            .to(Address::Speaker)
            .with_meta(crate::format::SPEAKER_META, serde_json::json!("senate"))
            .into_event(Seq(seq), chrono::Utc::now())
        };
        // Claim Seq(10) Inflight while s1 is live (begin_hibernation rightly refuses while
        // an Inflight item is unacknowledged), confirm Delivered, then hibernate sec1.
        let delivered_ev = desk_item(10, "already delivered");
        shared.store.enqueue(&sec1, &delivered_ev)?;
        assert_eq!(
            shared
                .store
                .claim_inflight(
                    &[(sec1.clone(), project.clone(), Seq(10))],
                    &s1.session_id,
                    s1.incarnation,
                )?
                .len(),
            1
        );
        assert!(!shared.store.begin_hibernation(&s1, &host1)?);
        shared.store.finish_inflight(
            &[(sec1.clone(), project.clone(), Seq(10))],
            &s1.session_id,
            s1.incarnation,
            "push",
        )?;

        assert!(shared.store.begin_hibernation(&s1, &host1)?);
        drop(owner1);
        shared.recover_hibernation()?;
        let paused1 = shared.store.paused(&sec1)?.unwrap();
        assert_eq!(paused1.phase, Some(Hibernated));

        // 1. Strict appointment order: wakeable hibernated sec1 stays #1 desk_pusher and in desired_seats.
        assert_eq!(shared.desk_pusher().as_ref(), Some(&sec1));
        assert!(
            shared
                .desired_seats()?
                .contains(&(sec1.clone(), project.clone()))
        );

        // Queue Seq(11) Pending while sec1 is Hibernated (not yet handed over).
        let pending_ev = desk_item(11, "awaiting wake");
        shared.store.enqueue(&sec1, &pending_ev)?;

        // 2. Wake of sec1 fails -> transitions Waking -> Failed.
        assert!(shared.store.transition_sleep(&paused1, Some(Waking))?);
        let waking1 = shared.store.paused(&sec1)?.unwrap();
        assert_eq!(shared.desk_pusher().as_ref(), Some(&sec1));
        assert!(shared.store.transition_sleep(&waking1, Some(Failed))?);
        shared.reconcile_desk_items();

        // Ghost presence is dropped for Failed sec1, desk_pusher fails over to sec2,
        // Pending Seq(11) hands over to sec2, and Inflight Seq(10) is NEVER re-dispatched.
        assert!(
            !shared
                .desired_seats()?
                .contains(&(sec1.clone(), project.clone()))
        );
        assert_eq!(shared.desk_pusher().as_ref(), Some(&sec2));
        assert_eq!(
            shared.store.item(&sec1, &project, Seq(10))?.unwrap().status,
            ItemStatus::Delivered
        );
        assert!(shared.store.item(&sec2, &project, Seq(10))?.is_none());
        assert_eq!(
            shared.store.item(&sec1, &project, Seq(11))?.unwrap().status,
            ItemStatus::Cancelled
        );
        assert_eq!(
            shared.store.item(&sec2, &project, Seq(11))?.unwrap().status,
            ItemStatus::Pending
        );

        shared.delivery_pass().await?;
        let delivered = lock(&pushes.0).clone();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].len(), 1);
        assert_eq!(delivered[0][0].seq, Seq(11));

        // 3. Queue Seq(12) on sec2, then revoke all desk secretaries before delivery_pass:
        // stale SPEAKER_META item is withdrawn ("desk-revoked") and never delivered.
        let revoked_ev = desk_item(12, "before revocation");
        shared.store.enqueue(&sec2, &revoked_ev)?;
        // A hook read the item before the office notice, but hasn't handed it over yet.
        let hook_snapshot = shared.store.item(&sec2, &project, Seq(12))?.unwrap();
        shared.set_office(Some(senate_core::Office {
            speaker: "senator::alice".parse()?,
            kind: senate_core::SenatorKind::Person,
            desk: Vec::new(),
            built_in: None,
            execution_proxies: Vec::new(),
        }));
        assert_eq!(shared.desk_pusher(), None);
        assert!(
            shared
                .recheck_batches(vec![hook_snapshot])
                .await?
                .0
                .is_empty()
        );
        let item12 = shared.store.item(&sec2, &project, Seq(12))?.unwrap();
        assert_eq!(item12.status, ItemStatus::Cancelled);
        assert_eq!(
            shared.store.local_deliveries(&revoked_ev)?[0]
                .via
                .as_deref(),
            Some("desk-revoked")
        );

        // Even if a stale SPEAKER_META item bypassed office reconciliation right before push,
        // delivery_pass rechecks presided_by(&s2.agent) and cancels it without pushing.
        let late_ev = desk_item(13, "stale post-revocation queue row");
        shared.store.enqueue(&s2.agent, &late_ev)?;
        shared.delivery_pass().await?;
        assert_eq!(lock(&pushes.0).len(), 1);
        assert_eq!(
            shared.store.local_deliveries(&late_ev)?[0].via.as_deref(),
            Some("desk-revoked")
        );
        Ok(())
    }
}
