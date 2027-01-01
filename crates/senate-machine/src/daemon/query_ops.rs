use super::*;
use crate::ipc::{ConferenceCatchUp, ConferencePosted, ConferenceView, PublishedDecision};
use senate_core::{ConferenceDetail, ConferenceId, ConferenceState, ConferenceSummary};

#[derive(PartialEq, Eq)]
enum RoomAccess {
    Full,
    Metadata,
    Published,
    Hidden,
}

fn hidden_room(id: &ConferenceId) -> IpcError {
    server_error(ApiClientError::Api {
        status: 404,
        code: "not_found".into(),
        message: format!("no such conference {id}"),
        epoch: None,
        candidates: vec![],
    })
}

/// The most events one conference read returns (SINS reads a room's
/// detail up to the same count).
const CONFERENCE_READ_CAP: usize = 500;

impl Shared {
    pub(super) async fn handoff_status(
        &self,
        committee: &CommitteeId,
    ) -> Result<Vec<(Seq, senate_core::api::HandoffView)>, IpcError> {
        if !self.machines.require_appointed.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        self.api
            .handoff_status(committee, Self::handoff_cutoff())
            .await
            .map_err(server_error)
    }

    fn handoff_cutoff() -> i64 {
        (chrono::Utc::now() - chrono::TimeDelta::hours(24)).timestamp()
    }

    /// How far the person had seen each of `roots` before they spoke.
    pub(super) fn seen_before(
        &self,
        committee: &CommitteeId,
        roots: &[Seq],
    ) -> Result<Vec<(Seq, Seq)>, IpcError> {
        Ok(self
            .store
            .seen(committee)
            .map_err(internal)?
            .into_iter()
            .filter(|(root, _)| roots.contains(root))
            .collect())
    }

    /// The person just spoke in `roots`: replying is reading, so they have
    /// seen each thread up to their words, but when an escalation to them
    /// arrived after what they had seen (`before`) that one was never shown:
    /// the thread's mark stays where it was, so it stays new. Returns the earliest such escalation
    /// still in force after their words, for the command to say so.
    ///
    /// When the server cannot say what is in force, nothing is marked: the
    /// person sees a thread again rather than miss an escalation.
    pub(super) async fn mark_after_speaking(
        &self,
        posted: &Posted,
        roots: &[Seq],
        before: &[(Seq, Seq)],
    ) -> Result<Option<Seq>, IpcError> {
        let board = match self.api.threads(&posted.committee, None).await {
            Ok(page) => page.threads,
            Err(e) => {
                tracing::debug!("could not tell what the reply left unseen: {e}");
                return Ok(None);
            }
        };
        let me = &self.config.person;
        let mut unseen: Option<Seq> = None;
        for root in roots {
            let crossed = board
                .iter()
                .find(|t| t.root == *root)
                .and_then(|t| t.escalation.as_ref())
                .filter(|e| &e.to == me && e.seq > seen_in(before, *root))
                .map(|e| e.seq);
            match crossed {
                // Only what was shown before they spoke counts as seen: the
                // mark is one number, and anything above it that was not
                // shown (the escalation, and what came with it) stays new.
                Some(esc) => unseen = Some(unseen.map_or(esc, |u| u.min(esc))),
                None => self.mark_seen_all(&posted.committee, &[*root], posted.seq)?,
            }
        }
        Ok(unseen)
    }

    /// The person has seen each of `roots` up to `seq`.
    pub(super) fn mark_seen_all(
        &self,
        committee: &CommitteeId,
        roots: &[Seq],
        seq: Seq,
    ) -> Result<(), IpcError> {
        for root in roots {
            self.store
                .mark_seen(committee, *root, seq)
                .map_err(internal)?;
        }
        Ok(())
    }

    pub(super) fn on_seen(
        &self,
        committee: &CommitteeId,
        marks: &[crate::ipc::ThreadSeen],
    ) -> Result<serde_json::Value, IpcError> {
        for m in marks {
            self.store
                .mark_seen(committee, m.thread, m.seen)
                .map_err(internal)?;
        }
        Ok(serde_json::json!({}))
    }

    pub(super) async fn on_thread(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        thread: Seq,
        mark_seen: bool,
    ) -> Result<ThreadReply, IpcError> {
        if let Some(room) = committee
            .as_ref()
            .filter(|c| senate_core::is_conference_stream(c))
        {
            return self.conference_thread(selector, room, thread).await;
        }
        let (session, committee) = self.session_and_committee(selector, committee)?;
        // Every page, including root resolution, observes the reader's current seat.
        let api = self.api_for_session(session.as_ref());
        let event = self.fetch_event_via(&api, &committee, thread).await?;
        let root = match event.thread {
            Some(seq) if seq != thread => self.fetch_event_via(&api, &committee, seq).await?,
            _ => event,
        };
        let handoff = if senate_core::Handoff::of(&root).is_some() {
            api.handoffs(&committee, &[root.seq])
                .await
                .map_err(server_error)?
                .pop()
                .map(|(_, info)| info)
        } else {
            None
        };
        let (roots, mut events) = self.thread_events_via(&api, &committee, root).await?;
        events.sort_by_key(|e| e.seq);
        if mark_seen
            && selector == &SessionSelector::default()
            && let Some(last) = events.last()
        {
            // Showing a thread is reading it: the person has seen all of it
            // (and of the thread it was relayed into).
            self.mark_seen_all(&committee, &roots, last.seq)?;
        }
        let state = if selector == &SessionSelector::default() {
            self.thread_state(&committee, roots[0], &events).await
        } else {
            None
        };
        Ok(ThreadReply {
            handoff,
            state,
            committee,
            root: roots[0],
            events,
        })
    }

    /// Open threads that wait on the calling session's agent (or, without
    /// a session, the named agent or every agent on the committee) or are
    /// escalated to this bridge's person. Another agent's threads are not
    /// in a session's inbox.
    ///
    /// Without a session this is the person's own read: it also lists, and
    /// keeps among the settled ones, the threads that wait on the person
    /// ([`senate_core::ThreadSummary::waits_on_person`]: something said to
    /// them they have not seen), with how far they have seen each. The rule
    /// for an agent's inbox is unchanged.
    pub(super) async fn on_inbox(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        agent: Option<Name>,
        all: bool,
    ) -> Result<InboxReply, IpcError> {
        let (session, committee) = self.session_and_committee(selector, committee)?;
        let api = self.api_for_session(session.as_ref());
        let for_person = session.is_none();
        let agents = match (session, agent) {
            (Some(s), _) => vec![s.agent],
            (None, Some(name)) => {
                vec![SenatorName::new(name).map_err(|e| IpcError::bad_request(e.to_string()))?]
            }
            (None, None) => self.agents_on(&committee),
        };
        let page = if self.machines.require_appointed.load(Ordering::SeqCst) {
            let since = Self::handoff_cutoff();
            api.inbox_page(
                &committee,
                since,
                if for_person { None } else { agents.first() },
            )
            .await
            .map_err(server_error)?
        } else {
            senate_core::api::InboxPage {
                threads: api
                    .threads(&committee, None)
                    .await
                    .map_err(server_error)?
                    .threads,
                handoffs: Vec::new(),
            }
        };
        let person = &self.config.person;
        let pending = if for_person && self.command_chain() {
            let who = SenatorName::new(person.clone())
                .map_err(|e| IpcError::bad_request(e.to_string()))?;
            let query = senate_core::api::PendingQuery {
                who: Some(who),
                ..Default::default()
            };
            let page = api
                .pending(&committee, &query)
                .await
                .map_err(server_error)?;
            Some(page.items)
        } else {
            None
        };
        let chairs = for_person
            && self
                .chair_of(&committee)
                .is_some_and(|c| c.name() == person);

        let seen: Vec<ThreadSeen> = if for_person {
            self.store
                .seen(&committee)
                .map_err(internal)?
                .into_iter()
                .map(|(thread, seen)| ThreadSeen { thread, seen })
                .collect()
        } else {
            Vec::new()
        };
        let mut reply = InboxReply {
            awaiting_chair: Vec::new(),
            handoffs: Vec::new(),
            committee,
            agents,
            person: person.clone(),
            threads: Vec::new(),
            settled: 0,
            seen,
            at_desk: Vec::new(),
            pending,
        };
        use senate_core::api::HandoffDirection::{Received, Sent};
        let mut assigned = std::collections::BTreeSet::new();
        // Receipts are discussions, so they need not be on the ordinary task page.
        for (root, view) in page.handoffs {
            let Some(list) = &view.listing else { continue };
            let waiting = list.direction == Received && list.settled.is_none();
            let sender = list.direction == Sent || list.peer.is_none();
            if for_person
                || reply
                    .agents
                    .iter()
                    .any(|a| sender && a == &list.from || waiting && a == &view.chair)
            {
                reply.handoffs.push((root, view));
            } else if waiting {
                assigned.insert(root);
            }
        }
        let roots: std::collections::BTreeSet<_> = reply.handoffs.iter().map(|(r, _)| *r).collect();
        let handed = |t: &senate_core::ThreadSummary| roots.contains(&t.root);
        // An agent's inbox also holds what waits on its word: work delivered to
        // it (or to it as the chair), and what a task needs it to decide.
        let chair = (!for_person)
            .then(|| self.chair_of(&reply.committee))
            .flatten();
        let presides = !for_person && reply.agents.first().is_some_and(|a| self.presides(a));
        let mut threads: Vec<_> = page
            .threads
            .into_iter()
            .filter(|t| handed(t) || t.state != senate_core::StatusState::Archived)
            .filter(|t| {
                handed(t)
                    || reply.agents.iter().any(|a| t.is_for(a))
                    || !for_person && awaits_word_of(t, &reply.agents, chair.as_ref(), presides)
                    || t.escalated_to.as_ref() == Some(person)
                    || for_person && t.directed_to(person).is_some()
                    || for_person && t.is_sponsored_by(person)
                    || chairs && t.to.contains(&Address::Chair)
                    || reply.lists(t.root)
            })
            .collect();
        // What waits on no one is left out and counted, unless asked for.
        // What waits on the person only because they have not seen it is
        // not settled, whatever the agents' rule says; sponsored threads stay
        // listed until their answer is read.
        let mut settled = 0;
        if !all {
            threads.retain(|t| {
                let waits = handed(t)
                    || t.waits().is_some()
                    || for_person && reply.waits_on_person(t).is_some()
                    || reply.lists(t.root)
                    || (for_person
                        && t.is_sponsored_by(person)
                        && t.commission_bucket(reply.seen_of(t.root))
                            != senate_core::CommissionBucket::CompletedRead);
                settled += usize::from(!waits);
                waits
            });
        }
        // Assignment changes ordinary visibility, never the acceptance decision.
        reply.awaiting_chair = threads
            .iter()
            .filter(|t| reply.agents.iter().any(|a| t.is_for(a)))
            .map(|t| t.root)
            .filter(|root| assigned.contains(root))
            .collect();
        reply.threads = threads;
        reply.settled = settled;
        if !for_person {
            reply.at_desk = self.desk_parked(&reply.committee, &reply.agents).await;
        }
        Ok(reply)
    }

    /// What `agents` sent to a seat on another committee that still lies
    /// on the Speaker's desk ([`ipc::DeskParked`]), oldest first: the
    /// desk's own list, so an item is gone from here once it is forwarded,
    /// answered or sent back. Best effort: an inbox does not fail, or
    /// wait long, for want of it.
    async fn desk_parked(
        &self,
        committee: &CommitteeId,
        agents: &[SenatorName],
    ) -> Vec<ipc::DeskParked> {
        let Ok(Ok(page)) =
            tokio::time::timeout(RECIPIENT_NOTE_TIMEOUT, self.api.docket(committee)).await
        else {
            return Vec::new();
        };
        let mut parked: Vec<ipc::DeskParked> = page
            .items
            .into_iter()
            .filter_map(|item| {
                let intended = item.intended?;
                let event = item.event;
                let sender = event.on_behalf_of.as_ref().unwrap_or(&event.from);
                agents
                    .iter()
                    .any(|agent| sender == &Address::senator(agent))
                    .then(|| ipc::DeskParked {
                        seq: event.seq,
                        kind: event.kind.clone(),
                        intended,
                        since: event.ts,
                        title: format::truncate_chars(&format::one_line(&event.body), 80).0,
                    })
            })
            .collect();
        parked.sort_by_key(|item| item.seq);
        parked
    }

    pub(super) async fn on_catch_up(
        &self,
        selector: &SessionSelector,
        limit: Option<usize>,
    ) -> Result<CatchUpReply, IpcError> {
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        let agent = session.agent.clone();
        let me = Address::senator(&agent);
        let limit = limit
            .unwrap_or(catch_up::DEFAULT_LIMIT)
            .clamp(1, api::MAX_PAGE);
        let (read_before, epoch) = self
            .api
            .cursor_with_epoch(&committee, api::CURSOR_READ, Some(&agent), false)
            .await
            .map_err(server_error)?;
        self.note_epoch(epoch.as_deref()).await;
        let generation = *self.generation.read().await;
        let page = match self.api.events(&committee, read_before, Some(limit)).await {
            Ok(page) => page,
            Err(e) => return Err(self.page_error(e).await),
        };
        self.note_epoch(page.epoch.as_deref()).await;
        // Never apply a read cursor from the previous log to reused seqs.
        let current = self.generation.read().await;
        if *current != generation
            || epoch
                .as_ref()
                .zip(page.epoch.as_ref())
                .is_some_and(|(a, b)| a != b)
        {
            return Err(IpcError::new(
                codes::SERVER,
                self.locale.pick(
                    "读取期间日志已重置，请重新调用 catch_up。",
                    "The log was reset during catch-up. Call catch_up again.",
                ),
            ));
        }
        // Read past everything on the page, including events this build
        // cannot show.
        let last = page.events.iter().filter_map(client::seq_of).max();
        let mut events = Vec::with_capacity(page.events.len());
        for value in page.events {
            match client::decode_event(value) {
                Decoded::Event(mut e) if e.committee == committee => {
                    self.mark_office(&agent, &mut e);
                    events.push(*e);
                }
                Decoded::Event(e) => tracing::warn!(
                    %committee,
                    seq = %e.seq,
                    other = %e.committee,
                    "catch_up skipped another committee's event"
                ),
                Decoded::Undecodable { seq, error } => tracing::warn!(
                    %committee,
                    seq = ?seq.map(|s| s.0),
                    "catch_up skipped an event this bridge cannot decode: {error}"
                ),
            }
        }
        let items: Vec<CatchUpItem> = catch_up::arrange(events, &me);
        let seen: Vec<ItemKey> = items
            .iter()
            .filter(|i| i.directed)
            .map(|i| (agent.clone(), i.event.committee.clone(), i.event.seq))
            .collect();
        let redelivered = !self.store.redelivered(&seen).map_err(internal)?.is_empty();
        // A companion reads without moving the agent's read position: what
        // it saw is still unread for the developer.
        if Self::is_companion(&session) {
            let reader = self.reader(&agent);
            return Ok(CatchUpReply {
                chair: self.chair_of(&committee),
                committee,
                me,
                people: reader.people,
                person_names: reader.person_names,
                own: reader.own.into_iter().collect(),
                user: reader.user,
                presides: reader.presides,
                items,
                has_more: page.has_more,
                read_before,
                read: read_before,
                redelivered,
                unsafe_ignore_execution_auth: reader.unsafe_ignore_execution_auth,
            });
        }
        let read = match last {
            Some(last) if last > read_before => self
                .api
                .put_cursor(&committee, api::CURSOR_READ, Some(&agent), last)
                .await
                .map_err(server_error)?,
            _ => read_before,
        };
        // Directed events the agent has now read need no push.
        self.store
            .read_through(
                &agent,
                &committee,
                read,
                Some((&session.session_id, session.incarnation)),
            )
            .map_err(internal)?;
        let reader = self.reader(&agent);
        Ok(CatchUpReply {
            chair: self.chair_of(&committee),
            committee,
            me,
            people: reader.people,
            person_names: reader.person_names,
            own: reader.own.into_iter().collect(),
            user: reader.user,
            presides: reader.presides,
            items,
            has_more: page.has_more,
            read_before,
            read,
            redelivered,
            unsafe_ignore_execution_auth: reader.unsafe_ignore_execution_auth,
        })
    }

    pub(super) fn join_name_timeout(&self) -> IpcError {
        IpcError::new(
            codes::SERVER,
            self.locale.pick(
                "确认 senator 名称时服务器超时。",
                "The server timed out confirming the senator name.",
            ),
        )
    }

    pub(super) async fn on_join(
        &self,
        selector: &SessionSelector,
        committee: CommitteeId,
        senator: Option<SenatorName>,
    ) -> Result<JoinReply, IpcError> {
        let session = self.resolve(selector)?;
        if Self::is_managed_acp(&session) {
            return Err(IpcError::bad_request(self.locale.pick(
                "托管 ACP 席位的委员会由配置固定，不能在会话内更改。",
                "A managed ACP seat's committee is fixed by configuration.",
            )));
        }
        let warning = match tokio::time::timeout(Duration::from_secs(5), self.api.me_stated()).await
        {
            Ok(Ok((me, confirmed))) => {
                self.note_triaged(me.triaged);
                self.note_senate(&me, confirmed);
                if !me.committees.is_empty() && !me.committees.contains(&committee) {
                    let known: Vec<&str> = me.committees.iter().map(CommitteeId::as_str).collect();
                    return Err(IpcError::bad_request(format!(
                        "{} cannot join `{committee}`; the server lists: {}",
                        Address::senator(&session.agent).in_text(),
                        known.join(", ")
                    )));
                }
                None
            }
            Ok(Err(e)) if senator.is_some() => return Err(server_error(e)),
            Err(_) if senator.is_some() => return Err(self.join_name_timeout()),
            Ok(Err(e)) => Some(format!(
                "could not confirm the committee with the server ({e}); joined anyway"
            )),
            Err(_) => Some("the server did not answer in time; joined anyway".to_string()),
        };
        let _binding = self.session_bindings.write().await;
        let alias = if let Some(name) = &senator {
            Some(
                tokio::time::timeout(
                    Duration::from_secs(5),
                    self.api
                        .set_alias(&session.agent, name, Some(&committee), false),
                )
                .await
                .map_err(|_| self.join_name_timeout())?
                .map_err(server_error)?,
            )
        } else {
            None
        };
        if alias.is_some() {
            self.forget_aliases();
        }
        let previous = session.committee().cloned();
        let session = self
            .store
            .join_session(&session.session_id, &committee)
            .map_err(internal)?;
        self.note_delivered(&session.session_id);
        self.committees_changed.notify_one();
        self.work.notify_one();
        Ok(JoinReply {
            session_id: session.session_id,
            agent: session.agent,
            committee,
            previous,
            alias,
            warning,
        })
    }

    /// The committee a request names, else the calling session's bound one.
    pub(super) fn target(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
    ) -> Result<CommitteeId, IpcError> {
        match committee {
            Some(committee) => Ok(committee),
            None => {
                let session = self.resolve(selector)?;
                self.bound(&session)
            }
        }
    }

    pub(super) async fn on_memory(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        query: String,
        limit: Option<usize>,
        all: bool,
    ) -> Result<ipc::MemoryReply, IpcError> {
        let committee = self.target(selector, committee)?;
        let query = query.trim().to_string();
        let ask = api::MemoryQuery {
            q: query.clone(),
            limit: Some(
                limit
                    .unwrap_or(api::DEFAULT_SEARCH)
                    .clamp(1, api::MAX_SEARCH),
            ),
            all,
        };
        let results = match self.api_for(selector).memory(&committee, &ask).await {
            Ok(results) => results,
            Err(e) => return Err(self.page_error(e).await),
        };
        Ok(ipc::MemoryReply {
            committee,
            query,
            points: results.points,
        })
    }

    /// The parent committee's context ([`crate::parent`]): this session's
    /// own committee as the Senate above has it, read with the person's
    /// token there, which stays here. Only an identified session asks, and
    /// it names no committee.
    pub(super) async fn on_parent_context(
        &self,
        selector: &SessionSelector,
        ask: &crate::parent::Ask,
    ) -> Result<crate::parent::ParentContextReply, IpcError> {
        if selector.session_id.is_none() && selector.claude_pid.is_none() {
            return Err(IpcError::new(
                codes::NO_SESSION,
                self.locale.pick(
                    "读取上级委员会的上下文要从一个已登记的会话发起。",
                    "Parent committee context is read from a registered session only.",
                ),
            ));
        }
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        let refused = |e: crate::parent::ParentError| IpcError::bad_request(e.message(self.locale));
        let Some(above) = &self.uplink else {
            return Err(refused(crate::parent::ParentError::NoParent));
        };
        // Asking alone would name the committee there.
        self.takes_part_above(&committee).await?;
        crate::parent::read(above, &committee, ask)
            .await
            .map_err(refused)
    }

    /// A person's correction (one target and its new text) or deletion of
    /// memory points, written as them.
    pub(super) async fn on_memory_edit(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        targets: Vec<Seq>,
        text: Option<String>,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let committee = self.target(selector, committee)?;
        let (payload, body) = match (text.map(|t| t.trim().to_owned()), targets.as_slice()) {
            (Some(text), [target]) if !text.is_empty() => (
                senate_core::MemoryPayload::Correct {
                    target: *target,
                    refs: Vec::new(),
                },
                text,
            ),
            (Some(_), _) => {
                return Err(IpcError::bad_request(
                    "a correction names one point and its new text",
                ));
            }
            (None, []) => return Err(IpcError::bad_request("name the points to delete")),
            (None, _) => (
                senate_core::MemoryPayload::Delete { targets },
                String::new(),
            ),
        };
        let mut event = NewEvent::new(committee, Kind::Note, self.person(), body)
            .with_meta(meta::MEMORY, payload.to_value());
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    pub(super) async fn on_search(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        query: String,
        limit: Option<usize>,
    ) -> Result<SearchReply, IpcError> {
        let committee = self.target(selector, committee)?;
        let query = query.trim().to_string();
        if query.is_empty() {
            return Err(IpcError::bad_request("`query` is empty"));
        }
        let limit = limit
            .unwrap_or(api::DEFAULT_SEARCH)
            .clamp(1, api::MAX_SEARCH);
        let page = match self
            .api_for(selector)
            .search(&committee, &query, Some(limit))
            .await
        {
            Ok(page) => page,
            Err(e) => return Err(self.page_error(e).await),
        };
        self.note_epoch(page.epoch.as_deref()).await;
        let mut events = Vec::with_capacity(page.events.len());
        for value in page.events {
            match client::decode_event(value) {
                Decoded::Event(e) if e.committee == committee => events.push(*e),
                Decoded::Event(e) => tracing::warn!(
                    %committee,
                    seq = %e.seq,
                    other = %e.committee,
                    "search skipped another committee's event"
                ),
                Decoded::Undecodable { seq, error } => tracing::warn!(
                    %committee,
                    seq = ?seq.map(|s| s.0),
                    "search skipped an event this bridge cannot decode: {error}"
                ),
            }
        }
        Ok(SearchReply {
            committee,
            query,
            events,
        })
    }

    /// An undirected `note` from the session's agent (or, without a
    /// session, the named or only agent on the committee); with `proposal`,
    /// a decision proposal ([`meta::PROPOSAL`]) for a person to confirm.
    pub(super) async fn on_post(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        agent: Option<Name>,
        body: String,
        proposal: bool,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let (session, committee) = self.session_and_committee(selector, committee)?;
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        let acting = Acting {
            committee: None,
            agent,
            as_person: false,
        };
        let from = self.speaker_for(session.as_ref(), &committee, &acting)?;
        let mut event = NewEvent::new(committee, Kind::Note, from, body);
        if proposal {
            event = event.with_meta(meta::PROPOSAL, serde_json::json!(PROPOSAL_DECISION));
        }
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    pub(super) async fn on_duty(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        senator: Option<SenatorName>,
        duty: String,
        as_person: bool,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let (session, committee) = self.session_and_committee(selector, committee)?;
        let acting = Acting {
            committee: None,
            agent: None,
            as_person,
        };
        let from = self.speaker_for(session.as_ref(), &committee, &acting)?;
        let senator = match (senator, from.as_senator()) {
            (Some(s), _) => s,
            (None, Some(me)) if !as_person => me.clone(),
            _ => {
                return Err(IpcError::bad_request("name the senator whose duty this is"));
            }
        };
        let payload = DutyPayload {
            senator,
            duty: senate_core::duty::normalize(&duty),
        };
        payload.check().map_err(IpcError::bad_request)?;
        let seat = (payload.senator.clone(), committee.clone());
        let mut event = payload.note(committee, from);
        if let Some(id) = id {
            event = event.with_id(id);
        }
        let posted = self.post(event).await?;
        self.seat_duty_declared(&seat.0, &seat.1);
        Ok(posted)
    }

    /// A simulated chat message. The caller is the coding session the
    /// command runs in when there is one (an agent, which the server
    /// refuses), else the person.
    pub(super) async fn on_chat_send(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        mut request: senate_core::chat_sim::SimulateChat,
    ) -> Result<senate_core::chat_sim::SimulatedChat, IpcError> {
        let (session, committee) = self.session_and_committee(selector, committee)?;
        if session.is_some() && request.as_person.is_some() {
            return Err(IpcError::new(
                codes::NOT_A_PERSON,
                self.locale.pick(
                    "会话不能以人员身份发言。",
                    "A session cannot speak as a person.",
                ),
            ));
        }
        request.by = Some(match session {
            Some(session) => session.agent,
            None => SenatorName::new(self.config.person.clone())
                .map_err(|e| IpcError::bad_request(e.to_string()))?,
        });
        self.api
            .simulate_chat(&committee, &request)
            .await
            .map_err(server_error)
    }

    pub(super) async fn on_chat_thread(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        message_ref: &str,
    ) -> Result<senate_core::chat_sim::SimTranscript, IpcError> {
        let (_, committee) = self.session_and_committee(selector, committee)?;
        self.api
            .simulated_chat(&committee, message_ref)
            .await
            .map_err(server_error)
    }

    pub(super) async fn on_brief(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
    ) -> Result<ipc::CommitteeBrief, IpcError> {
        let committee = self.target(selector, committee)?;
        let brief = self
            .api_for(selector)
            .brief(&committee)
            .await
            .map_err(server_error)?;
        Ok(ipc::CommitteeBrief {
            brief,
            chair_authority: if self.machines.require_appointed.load(Ordering::SeqCst) {
                Some(self.verified_chair_info(&committee).await?)
            } else {
                None
            },
        })
    }

    fn conference_actor(&self, selector: &SessionSelector) -> Result<Address, IpcError> {
        if selector == &SessionSelector::default() {
            Ok(self.person())
        } else {
            let session = self.resolve(selector)?;
            Ok(Address::senator(&session.agent))
        }
    }

    pub(super) async fn on_conference_convene(
        &self,
        selector: &SessionSelector,
        mut body: senate_core::CreateConferenceRequest,
        key: Option<senate_core::conference::ConferenceCreateKey>,
    ) -> Reply {
        // Resolve once on every attempt. Never accept an actor from IPC.
        let mut api = self.api.clone();
        body.from = Some(if selector == &SessionSelector::default() {
            self.person()
        } else {
            let session = match self.resolve(selector) {
                Ok(session) => session,
                Err(error) => return Reply::err(error),
            };
            let bound = match self.bound(&session) {
                Ok(bound) => bound,
                Err(error) => return Reply::err(error),
            };
            if body
                .review
                .origin
                .as_ref()
                .is_some_and(|origin| origin != &bound)
            {
                return Reply::err(IpcError::bad_request(self.locale.pick(
                    "召集委员会必须与会话所属委员会一致",
                    "Origin must match the session committee",
                )));
            }
            api = api.for_committee(bound.clone());
            body.review.origin = Some(bound);
            Address::senator(&session.agent)
        });
        body.profile = body
            .profile
            .or_else(|| self.config.conference.profile.clone());
        let reply = match key {
            Some(key) => match api.convene_conference_by_key(&key, &body).await {
                Ok(room) => Reply::ok(&room),
                Err(error) if matches!(error.status(), Some(404 | 405)) => {
                    return Reply::err(IpcError::new(
                        codes::SERVER,
                        self.locale.pick(
                            "此服务器不支持使用幂等键建会",
                            "Keyed conference creation is not supported by this server",
                        ),
                    ));
                }
                Err(error) if error.definitive_rejection() => {
                    return Reply::err(server_error(error));
                }
                Err(_) => {
                    return Reply::err(IpcError::new(
                        "conference_outcome_unknown",
                        ipc::conference_unknown(&key, self.locale),
                    ));
                }
            },
            None => match api.convene_conference(&body).await {
                Ok(summary) => Reply::ok(&summary),
                Err(error) => return Reply::err(server_error(error)),
            },
        };
        self.publish(WatchEvent::ConferencesChanged);
        reply
    }

    // The API authenticates the person. Narrow that ceiling before returning
    // any room data to a verified session, including the detail fallback.
    async fn room_access(
        &self,
        session: &Session,
        room: &ConferenceSummary,
        listing: bool,
    ) -> Result<RoomAccess, IpcError> {
        let actor = Address::senator(&session.agent);
        if room.convener==actor || room.seats.iter().any(|seat| matches!(&seat.status, senate_core::SeatStatus::Seated{participant,..} if participant==&actor)){
            return Ok(RoomAccess::Full);
        }
        let bound = session.committee();
        if room.origin.is_some() && bound == room.origin.as_ref() {
            return Ok(RoomAccess::Metadata);
        }
        let invited = bound.is_some_and(|c| {
            room.seats
                .iter()
                .any(|seat| seat.committee.as_ref() == Some(c))
        });
        let published =
            !listing && room.state == ConferenceState::Adjourned && room.decision_record.is_some();
        if !invited && !published {
            return Ok(RoomAccess::Hidden);
        }
        if let Some(origin) = &room.origin {
            match self.api.committee_visibility(origin).await {
                Ok(info) if !info.private => (),
                Ok(_)
                | Err(ApiClientError::Api {
                    status: 403 | 404, ..
                }) => return Ok(RoomAccess::Hidden),
                Err(e) => return Err(server_error(e)),
            }
        }
        Ok(if invited {
            RoomAccess::Metadata
        } else {
            RoomAccess::Published
        })
    }

    pub(super) async fn on_conference_list(
        &self,
        selector: &SessionSelector,
    ) -> Result<senate_core::ConferenceList, IpcError> {
        let session = (selector != &SessionSelector::default())
            .then(|| self.resolve(selector))
            .transpose()?;
        let mut list = self.api.list_conferences().await.map_err(server_error)?;
        if let Some(session) = session {
            let mut visible = Vec::new();
            for room in list.conferences {
                if matches!(
                    self.room_access(&session, &room, true).await?,
                    RoomAccess::Full | RoomAccess::Metadata
                ) {
                    visible.push(room);
                }
            }
            list.conferences = visible;
        }
        Ok(list)
    }

    async fn published_decision(
        &self,
        room: ConferenceSummary,
    ) -> Result<PublishedDecision, IpcError> {
        let hidden = || hidden_room(&room.id);
        let reference = room.decision_record.ok_or_else(hidden)?;
        let origin = room
            .origin
            .filter(|o| *o == reference.committee)
            .ok_or_else(hidden)?;
        // The convener can publish a different summary from the internal report.
        let event = self
            .fetch_event_via(&self.api, &origin, reference.record_seq)
            .await
            .map_err(|_| hidden())?;
        let decision = event
            .meta
            .get(senate_core::meta::CONFERENCE_DECISION)
            .ok_or_else(hidden)?;
        if decision["conference_id"].as_str() != Some(room.id.as_str()) {
            return Err(hidden());
        }
        let summary = decision["summary"].as_str().ok_or_else(hidden)?.to_owned();
        let adjourned_at = room.adjourned_at.ok_or_else(hidden)?;
        let decisions = room.report.ok_or_else(hidden)?.decisions;
        Ok(PublishedDecision {
            id: room.id,
            topic: room.topic,
            origin,
            state: room.state,
            adjourned_at,
            summary,
            decisions,
        })
    }

    async fn room_for(
        &self,
        selector: &SessionSelector,
        id: &ConferenceId,
    ) -> Result<(ConferenceView<ConferenceDetail>, Option<SenatorName>), IpcError> {
        let session = (selector != &SessionSelector::default())
            .then(|| self.resolve(selector))
            .transpose()?;
        let mut detail = self.api.get_conference(id).await.map_err(|e| match e {
            ApiClientError::Api {
                status: 403 | 404, ..
            } if session.is_some() => hidden_room(id),
            e => server_error(e),
        })?;
        let Some(session) = session else {
            return Ok((ConferenceView::Room(detail), None));
        };
        match self.room_access(&session, &detail.summary, false).await? {
            RoomAccess::Full => Ok((ConferenceView::Room(detail), Some(session.agent))),
            RoomAccess::Metadata => {
                detail.events.clear();
                Ok((ConferenceView::Room(detail), None))
            }
            RoomAccess::Published => Ok((
                ConferenceView::Published(self.published_decision(detail.summary).await?),
                None,
            )),
            RoomAccess::Hidden => Err(hidden_room(id)),
        }
    }

    pub(super) async fn on_conference_get(
        &self,
        selector: &SessionSelector,
        id: ConferenceId,
    ) -> Result<ConferenceView<ConferenceDetail>, IpcError> {
        self.room_for(selector, &id).await.map(|(view, _)| view)
    }

    pub(super) async fn on_conference_read(
        &self,
        selector: &SessionSelector,
        id: ConferenceId,
        after: Seq,
    ) -> Result<ConferenceView<ConferenceCatchUp>, IpcError> {
        let (view, reader) = self.room_for(selector, &id).await?;
        let detail = match view {
            ConferenceView::Room(detail) => detail,
            ConferenceView::Published(decision) => return Ok(ConferenceView::Published(decision)),
        };
        let (events, has_more) = match reader.as_ref() {
            Some(reader) => {
                self.room_events(&id, reader, after, None, CONFERENCE_READ_CAP)
                    .await?
            }
            None => None,
        }
        .unwrap_or_else(|| {
            let events: Vec<Event> = detail
                .events
                .iter()
                .filter(|e| e.seq > after)
                .take(CONFERENCE_READ_CAP)
                .cloned()
                .collect();
            let more = detail.events.iter().filter(|e| e.seq > after).count() > events.len();
            (events, more)
        });
        Ok(ConferenceView::Room(ConferenceCatchUp {
            summary: detail.summary,
            next_after: events.last().map_or(after, |e| e.seq),
            events,
            after,
            has_more,
        }))
    }

    /// Up to `cap` events of room `id` after `after` (and before `until`)
    /// as `reader` reads them, oldest first, and whether more follow;
    /// `None` when the server refuses `reader` the room's events route.
    async fn room_events(
        &self,
        id: &senate_core::ConferenceId,
        reader: &SenatorName,
        after: Seq,
        until: Option<Seq>,
        cap: usize,
    ) -> Result<Option<(Vec<Event>, bool)>, IpcError> {
        let mut events = Vec::new();
        let mut cursor = after;
        loop {
            let page = match self
                .api
                .conference_events(id, cursor, api::MAX_PAGE, reader)
                .await
            {
                Ok(page) => page,
                Err(e) if e.status() == Some(403) && events.is_empty() => return Ok(None),
                Err(e) => return Err(server_error(e)),
            };
            let mut progressed = false;
            for value in page.events {
                let decoded = client::decode_event(value);
                let Some(seq) = decoded.seq().filter(|seq| *seq > cursor) else {
                    continue;
                };
                if until.is_some_and(|until| seq >= until) {
                    return Ok(Some((events, false)));
                }
                cursor = seq;
                progressed = true;
                if let Decoded::Event(e) = decoded {
                    events.push(*e);
                }
                if events.len() >= cap {
                    return Ok(Some((events, true)));
                }
            }
            if !page.has_more || !progressed {
                return Ok(Some((events, false)));
            }
        }
    }

    /// `thread` on a conference room: the post at `seq` and what followed
    /// it in the room, read as [`Self::on_conference_read`] reads it, so a
    /// seated or invited attendee is served and anyone else refused.
    async fn conference_thread(
        &self,
        selector: &SessionSelector,
        room: &CommitteeId,
        seq: Seq,
    ) -> Result<ThreadReply, IpcError> {
        let id = room
            .as_str()
            .parse::<senate_core::ConferenceId>()
            .map_err(|e| IpcError::bad_request(e.to_string()))?;
        let ConferenceView::Room(read) = self
            .on_conference_read(selector, id.clone(), Seq(seq.0.saturating_sub(1)))
            .await?
        else {
            return Err(hidden_room(&id));
        };
        if read.events.first().is_none_or(|e| e.seq != seq) {
            return Err(IpcError::bad_request(format!(
                "no event at seq {seq} in conference {room}"
            )));
        }
        Ok(ThreadReply {
            handoff: None,
            state: None,
            committee: room.clone(),
            root: seq,
            events: read.events,
        })
    }

    /// Which of the seated agents `post` names in `to` it notifies under
    /// Senate's bound, and which it does not reach ([`ConferencePosted`]),
    /// folded from the room log as each recipient's daemon folds it.
    async fn addressed_of(
        &self,
        id: &senate_core::ConferenceId,
        sender: &Address,
        post: &senate_core::PostConferenceEventResponse,
    ) -> Result<(Vec<Address>, Vec<Address>), IpcError> {
        let people = self.people();
        let named: Vec<&SenatorName> = post
            .event
            .to
            .iter()
            .filter_map(|to| people.as_agent(to))
            .filter(|agent| Address::senator(agent) != *sender)
            .filter(|agent| !post.push_targets.contains(&Address::senator(agent)))
            .collect();
        if named.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let detail = self.api.get_conference(id).await.map_err(server_error)?;
        let mut seated = vec![detail.summary.convener.clone()];
        seated.extend(
            detail
                .summary
                .seats
                .iter()
                .filter_map(|seat| match &seat.status {
                    senate_core::SeatStatus::Seated { participant, .. } => {
                        Some(participant.clone())
                    }
                    _ => None,
                }),
        );
        let mut history = detail.events;
        history.retain(|e| e.seq < post.event.seq);
        let last = history.last().map_or(Seq::ZERO, |e| e.seq);
        if last.next() < post.event.seq
            && let Some(reader) = sender.as_senator()
            && let Some((rest, _)) = self
                .room_events(id, reader, last, Some(post.event.seq), usize::MAX)
                .await?
        {
            history.extend(rest);
        }
        let mut floor = crate::conference_floor::AddressedFloor::default();
        for event in &history {
            floor.observe(event, &people);
        }
        let notified: Vec<Address> = floor
            .observe(&post.event, &people)
            .into_iter()
            .map(|(agent, _)| Address::senator(&agent))
            .filter(|agent| seated.contains(agent))
            .collect();
        let held = named
            .into_iter()
            .map(Address::senator)
            .filter(|agent| seated.contains(agent) && !notified.contains(agent))
            .collect();
        Ok((notified, held))
    }

    pub(super) async fn on_conference_rsvp(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
        mut action: senate_core::ConferenceRsvpAction,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let actor = self.conference_actor(selector)?;
        match &mut action {
            senate_core::ConferenceRsvpAction::Attend { participant, .. }
                if participant.is_none() =>
            {
                *participant = Some(actor);
            }
            senate_core::ConferenceRsvpAction::Delegate { delegated_by, .. }
                if delegated_by.is_none() =>
            {
                *delegated_by = Some(actor);
            }
            _ => {}
        }
        let (target, acting) = match &mut action {
            senate_core::ConferenceRsvpAction::Attend {
                target,
                participant,
            } => (target, participant.clone()),
            senate_core::ConferenceRsvpAction::Delegate {
                target,
                delegated_by,
                ..
            } => (target, delegated_by.clone()),
        };
        if target.is_none()
            && let Some(Address::Senator(acting)) = acting
        {
            *target = self.rsvp_seat(selector, &id, &acting).await?;
        }
        let summary = self
            .api
            .rsvp_conference(&id, &action)
            .await
            .map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        Ok(summary)
    }

    /// The invited seat an RSVP without a target is for. SINS would take
    /// the first seat the person can reach, and one person's other session
    /// may hold it. Refuses, naming the targets, unless exactly one seat fits
    /// `acting` ([`senate_core::resolve_rsvp_seat`]). `None` leaves an
    /// adjourned room to SINS, which keeps it read-only.
    async fn rsvp_seat(
        &self,
        selector: &SessionSelector,
        id: &senate_core::ConferenceId,
        acting: &SenatorName,
    ) -> Result<Option<senate_core::Locator>, IpcError> {
        let own = if selector == &SessionSelector::default() {
            None
        } else {
            self.resolve(selector)?.committee().cloned()
        };
        let room = self.api.get_conference(id).await.map_err(server_error)?;
        if room.summary.state == senate_core::ConferenceState::Adjourned {
            return Ok(None);
        }
        let mut chairs = BTreeMap::new();
        for seat in &room.summary.seats {
            if let (Address::Chair, Some(committee)) = (seat.target.address(), &seat.committee)
                && !chairs.contains_key(committee)
            {
                // A chair the person cannot read only narrows the choice.
                let chair = self.api.chair(committee).await.ok().and_then(|c| c.chair);
                chairs.insert(committee.clone(), chair);
            }
        }
        senate_core::resolve_rsvp_seat(&room.summary.seats, acting, own.as_ref(), |c| {
            chairs.get(c).cloned().flatten()
        })
        .map(Some)
        .map_err(|unresolved| {
            let targets = unresolved
                .candidates()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            IpcError::bad_request(match (&unresolved, self.locale) {
                (senate_core::UnresolvedSeat::NoSeat { .. }, Locale::Zh) => format!(
                    "senator::{acting} 不持有本会议的任何受邀席位；请用 target 指定席位（受邀：{targets}）"
                ),
                (senate_core::UnresolvedSeat::Ambiguous { .. }, Locale::Zh) => format!(
                    "多个受邀席位都适用于 senator::{acting}；请用 target 指定其一（{targets}）"
                ),
                _ => unresolved.to_string(),
            })
        })
    }

    pub(super) async fn on_conference_signoff(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
        stance: senate_core::conference::Stance,
        note: Option<String>,
        target: Option<senate_core::Locator>,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let request = senate_core::conference::SignoffRequest {
            from: Some(self.conference_actor(selector)?),
            stance,
            note,
            target,
        };
        let summary = self
            .api
            .signoff_conference(&id, &request)
            .await
            .map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        Ok(summary)
    }

    pub(super) async fn on_conference_escalate(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let request = senate_core::conference::EscalateOverdueRequest {
            from: Some(self.conference_actor(selector)?),
        };
        self.api
            .escalate_conference(&id, &request)
            .await
            .map_err(server_error)
    }

    pub(super) async fn on_conference_start(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let _ = self.conference_actor(selector)?;
        let summary = self.api.start_conference(&id).await.map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        Ok(summary)
    }

    pub(super) async fn on_conference_post(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
        body: String,
        to: Vec<Address>,
    ) -> Result<ConferencePosted, IpcError> {
        let from = self.conference_actor(selector)?;
        let resp = self
            .api
            .post_conference_event(
                &id,
                &senate_core::PostConferenceEventRequest {
                    from: from.clone(),
                    body,
                    kind: None,
                    to,
                    meta: Default::default(),
                },
            )
            .await
            .map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        // The post is in: what it reaches is a report, never a failure.
        let (addressed, held) = self
            .addressed_of(&id, &from, &resp)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(conference = %id, "working out a post's addressed notifications: {e}");
                (Vec::new(), Vec::new())
            });
        Ok(ConferencePosted {
            response: resp,
            addressed,
            held,
        })
    }

    pub(super) async fn on_conference_adjourn(
        &self,
        selector: &SessionSelector,
        id: senate_core::ConferenceId,
        summary: String,
        decisions: Vec<String>,
        action_items: Vec<senate_core::ConferenceActionItem>,
        decision: senate_core::conference::DecisionOptions,
    ) -> Result<senate_core::ConferenceSummary, IpcError> {
        let from = self.conference_actor(selector)?;
        let res = self
            .api
            .adjourn_conference(
                &id,
                &senate_core::AdjournConferenceRequest {
                    decision,
                    summary,
                    decisions,
                    action_items,
                    from: Some(from),
                },
            )
            .await
            .map_err(server_error)?;
        self.publish(WatchEvent::ConferencesChanged);
        Ok(res)
    }

    pub(super) async fn on_bound(
        &self,
        selector: &SessionSelector,
    ) -> Result<BoundReply, IpcError> {
        let session = self.resolve(selector)?;
        // A legacy MCP pushes before it records the checkpoint. Withhold
        // its working directory unless this host also approves the push.
        let push_allowed = self.check_handoff(&session.agent).await.is_ok();
        Ok(BoundReply {
            push_allowed,
            committee: session.committee().cloned(),
            session_id: session.session_id,
            cwd: push_allowed.then_some(session.cwd),
        })
    }
}

/// Whether `thread` waits on the word of one of `agents`: work to accept
/// ([`senate_core::WaitsOn::Acceptance`]) or something to decide
/// ([`senate_core::WaitsOn::Decision`]). It is put to one of them by name, to
/// the committee's chair, who is `chair`, or to the Speaker, when one of them
/// `presides`.
pub(super) fn awaits_word_of(
    thread: &senate_core::ThreadSummary,
    agents: &[SenatorName],
    chair: Option<&SenatorName>,
    presides: bool,
) -> bool {
    use senate_core::WaitsOn;
    let Some(WaitsOn::Acceptance { owner } | WaitsOn::Decision { owner }) = thread.waits() else {
        return false;
    };
    match owner {
        Address::Chair => chair.is_some_and(|chair| agents.contains(chair)),
        Address::Speaker => presides,
        owner => agents.iter().any(|agent| owner == Address::senator(agent)),
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use senate_core::{Kind, NewEvent, StatusPayload, StatusState, TaskBoard, meta};

    use super::*;

    /// The opener's inbox holds work delivered to it for acceptance; the
    /// chair's, what is handed to `chair`.
    #[test]
    fn delivered_work_waits_in_its_acceptance_owners_inbox() {
        let committee = CommitteeId::new("refund-v2").unwrap();
        let claude: SenatorName = "claude".parse().unwrap();
        let codex: SenatorName = "codex".parse().unwrap();
        let people = senate_core::People::new([senate_core::Name::new("alice").unwrap()]);
        let mut board = TaskBoard::new(people);
        let put = |board: &mut TaskBoard, e: NewEvent, seq: u64| {
            board.observe(&e.into_event(Seq(seq), Utc::now()));
        };
        put(
            &mut board,
            NewEvent::new(
                committee.clone(),
                Kind::Request,
                Address::senator(&claude),
                "Fix it",
            )
            .to(Address::senator(&codex)),
            1,
        );
        let mut status = StatusPayload::new(StatusState::Active);
        status.awaiting_acceptance = true;
        put(
            &mut board,
            NewEvent::new(
                committee.clone(),
                Kind::Status,
                Address::senator(&codex),
                "",
            )
            .in_thread(Seq(1))
            .with_meta(meta::STATUS, status.value()),
            2,
        );
        put(
            &mut board,
            NewEvent::new(
                committee.clone(),
                Kind::Answer,
                Address::senator(&codex),
                "Done",
            )
            .in_thread(Seq(1))
            .to(Address::senator(&claude)),
            3,
        );
        let t = board.get(Seq(1)).unwrap().clone();
        assert!(awaits_word_of(
            &t,
            std::slice::from_ref(&claude),
            None,
            false,
        ));
        assert!(!awaits_word_of(
            &t,
            std::slice::from_ref(&codex),
            None,
            false,
        ));

        // Handed to `chair`: the chair's, nobody else's.
        let mut to_chair = StatusPayload::new(StatusState::Active);
        to_chair.awaiting_acceptance = true;
        to_chair.next_owner = Some(Address::Chair);
        put(
            &mut board,
            NewEvent::new(
                committee.clone(),
                Kind::Status,
                Address::senator(&codex),
                "",
            )
            .in_thread(Seq(1))
            .with_meta(meta::STATUS, to_chair.value()),
            4,
        );
        let t = board.get(Seq(1)).unwrap().clone();
        assert!(!awaits_word_of(
            &t,
            std::slice::from_ref(&claude),
            None,
            false,
        ));
        assert!(awaits_word_of(
            &t,
            std::slice::from_ref(&claude),
            Some(&claude),
            false,
        ));

        // Archived (accepted): it waits on no one.
        put(
            &mut board,
            NewEvent::new(committee, Kind::Status, Address::senator(&claude), "")
                .in_thread(Seq(1))
                .with_meta(
                    meta::STATUS,
                    StatusPayload::new(StatusState::Archived).value(),
                ),
            5,
        );
        let t = board.get(Seq(1)).unwrap().clone();
        assert!(!awaits_word_of(
            &t,
            std::slice::from_ref(&claude),
            Some(&claude),
            false,
        ));
    }

    /// What a task asks an office is in the inbox of whoever holds it.
    #[test]
    fn a_question_to_an_office_waits_in_its_holders_inbox() {
        let committee = CommitteeId::new("refund-v2").unwrap();
        let [claude, codex]: [SenatorName; 2] = ["claude", "codex"].map(|n| n.parse().unwrap());
        let people = senate_core::People::new([senate_core::Name::new("alice").unwrap()]);
        let mut board = TaskBoard::new(people);
        let from = Address::senator(&codex);
        let root = NewEvent::new(
            committee.clone(),
            Kind::Request,
            Address::senator(&claude),
            "Fix it",
        );
        board.observe(&root.to(from.clone()).into_event(Seq(1), Utc::now()));
        let mut ask = |on: Address, seq: u64| {
            let mut status = StatusPayload::new(StatusState::Suspended);
            status.waiting_on = Some(on.clone());
            let event = NewEvent::new(committee.clone(), Kind::Status, from.clone(), "")
                .in_thread(Seq(1))
                .to(on)
                .with_meta(meta::STATUS, status.value());
            board.observe(&event.into_event(Seq(seq), Utc::now()));
            board.get(Seq(1)).unwrap().clone()
        };
        let waits_for = |task: &senate_core::ThreadSummary, agent, chair, presides| {
            awaits_word_of(task, std::slice::from_ref(agent), chair, presides)
        };
        let task = ask(Address::Chair, 2);
        assert!(waits_for(&task, &claude, Some(&claude), false));
        assert!(!waits_for(&task, &claude, Some(&codex), true));
        let task = ask(Address::Speaker, 3);
        assert!(waits_for(&task, &claude, None, true));
        assert!(!waits_for(&task, &claude, Some(&claude), false));
        let task = ask(Address::senator(&claude), 4);
        assert!(waits_for(&task, &claude, None, false));
        assert!(!waits_for(&task, &codex, Some(&codex), true));
    }
}
