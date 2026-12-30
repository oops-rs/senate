//! Governance over the bridge socket: proposals, agendas and standing
//! orders ([`senate_core::api::governance`]).
//!
//! Reads go to the server as the caller sees them: a session reads with
//! its committee scope ([`Shared::api_for`]), the person without one.
//! Opening or revising a proposal is a session's own act (or the person's
//! with no session); a session running a standing order's confined run
//! ([`super::order_runner`]) has its run named on what it proposes.
//! Resolving, enacting, running and administering are the person's alone:
//! [`super::approval_guard::request_effect`] refuses them from an agent's
//! process tree before they get here, and the server checks that the
//! token's principal is a person.

use senate_core::api::{
    self as core_api, AgendasPage, CompleteOrderRunRequest, CompleteOrderRunResponse,
    OrderStateChange, OrderTokenAdmin, OrderTokenResponse, OrdersPage, PendingMattersPage,
    ProposalAction, ProposalDetail, ProposalStateFilter, ProposalsPage, PutAgendaRequest,
    PutOrderStateRequest, ResolveProposalRequest, ResolveProposalResponse, RunOrderRequest,
    RunOrderResponse,
};
use senate_core::standing_order::{MAX_RUN_SUMMARY_CHARS, OrderRunPayload, OrderScope};
use senate_core::{
    AgendaRecord, AgendaState, OrderRunOutcome, ProposalPayload, StandingOrderRecord,
};

use super::*;

/// The summary an advisory run settled by an `answer` carries: the
/// answer's first line that says something, at most this many characters.
const ANSWER_SUMMARY_CHARS: usize = 400;

/// How long an `answer` waits for the advisory run it settles.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(3);

/// The first non-empty line of `text`, control characters dropped, at most
/// `max` characters: one line a completion's summary may carry.
pub(super) fn one_line(text: &str, max: usize) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line: String = line.chars().filter(|c| !c.is_control()).take(max).collect();
    (!line.is_empty()).then_some(line)
}

/// The threads of one committee that stand closed, and who closed each.
/// A proposal can be put away without a vote: its thread is archived. One
/// revised, or taken up again, after that is open once more.
#[derive(Debug, Clone, Default)]
pub(super) struct ClosedThreads {
    read: Seq,
    by: std::collections::BTreeMap<Seq, senate_core::Address>,
}

impl ClosedThreads {
    fn observe(&mut self, event: &senate_core::Event) {
        let Some(root) = event.thread else { return };
        match senate_core::StatusPayload::of(event) {
            Some(status) if status.state == senate_core::StatusState::Archived => {
                self.by.insert(root, event.from.clone());
            }
            Some(_) => {
                self.by.remove(&root);
            }
            None if ProposalPayload::of(event).is_some() => {
                self.by.remove(&root);
            }
            None => {}
        }
    }

    /// Whether the proposal at `root` was put away by a person or by its
    /// own author. Nobody else can take it out of the person's sight.
    fn settles(
        &self,
        root: Seq,
        author: &senate_core::Address,
        people: &senate_core::People,
    ) -> bool {
        self.by.get(&root).is_some_and(|by| {
            by == author || by.as_senator().is_some_and(|name| people.is_person(name))
        })
    }
}

impl Shared {
    /// The client for a request that may be the person's own: the server hears
    /// from it how this daemon knows that ([`approval_guard::in_person`]). For
    /// what a person decides the token alone is not enough while the command
    /// chain is on.
    pub(super) fn person_api(&self) -> ApiClient {
        self.api.in_person(approval_guard::in_person())
    }

    /// The committee a governance read acts on and the client it reads
    /// with: the session's scope when there is a session.
    fn governance_read(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
    ) -> Result<(CommitteeId, ApiClient), IpcError> {
        let committee = self.target(selector, committee)?;
        Ok((committee, self.api_for(selector)))
    }

    pub(super) async fn on_proposals(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        state: ProposalStateFilter,
    ) -> Result<ProposalsPage, IpcError> {
        let (committee, api) = self.governance_read(selector, committee)?;
        let mut page = api
            .proposals(&committee, state)
            .await
            .map_err(server_error)?;
        if state == ProposalStateFilter::Open
            && let Some(oldest) = page.proposals.iter().map(|p| p.root_seq).min()
        {
            let closed = self
                .closed_proposals(&api, &committee, oldest, page.head)
                .await?;
            let people = self.people();
            page.proposals
                .retain(|p| !closed.settles(p.root_seq, &p.author, &people));
        }
        Ok(page)
    }

    /// Which threads of `committee` since `oldest` were closed, up to `head`.
    /// Only what was written since the last read is fetched again.
    async fn closed_proposals(
        &self,
        api: &ApiClient,
        committee: &CommitteeId,
        oldest: Seq,
        head: Seq,
    ) -> Result<ClosedThreads, IpcError> {
        let mut all = self.closed_proposals.lock().await;
        let known = all.entry(committee.clone()).or_default();
        if known.read > head {
            // Another log took its place.
            *known = ClosedThreads::default();
        }
        // Nothing before the oldest open proposal can close it.
        known.read = known.read.max(oldest);
        while known.read < head {
            let page = api
                .events(committee, known.read, Some(senate_core::api::MAX_PAGE))
                .await
                .map_err(server_error)?;
            let Some(last) = page.events.iter().filter_map(crate::client::seq_of).max() else {
                break;
            };
            for value in page.events {
                if let crate::client::Decoded::Event(event) = crate::client::decode_event(value) {
                    known.observe(&event);
                }
            }
            known.read = last;
        }
        Ok(known.clone())
    }

    pub(super) async fn on_proposal_get(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        root_seq: Seq,
    ) -> Result<ProposalDetail, IpcError> {
        let (committee, api) = self.governance_read(selector, committee)?;
        api.proposal(&committee, root_seq)
            .await
            .map_err(server_error)
    }

    /// Open a v1 proposal, or with `thread` revise the open one rooted
    /// there: a `note` carrying the snapshot in `meta.proposal`.
    pub(super) async fn on_proposal_submit(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        thread: Option<Seq>,
        mut payload: ProposalPayload,
        body: String,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let (session, committee) = self.session_and_committee(selector, committee)?;
        if let Some(run) = session.as_ref().and_then(|s| self.order_run_of(s)) {
            if run.committee != committee {
                return Err(IpcError::bad_request(self.locale.pick(
                    format!("常设令运行会话只能在 `{}` 上提出议案。", run.committee),
                    format!(
                        "A standing order's run proposes only on `{}`.",
                        run.committee
                    ),
                )));
            }
            // The run's own provenance, whatever the caller wrote: what
            // the person rejects teaches this order's next runs.
            payload.origin_order = Some(run.order.clone());
            payload.origin_order_rev = Some(run.order_rev);
        }
        // An empty body says nothing more than the resolution.
        let body = if body.trim().is_empty() {
            payload.resolution.clone()
        } else {
            body
        };
        payload.validate(&body).map_err(IpcError::bad_request)?;
        let acting = Acting {
            committee: None,
            agent: None,
            as_person: session.is_none(),
        };
        let from = self.speaker_for(session.as_ref(), &committee, &acting)?;
        let mut event = NewEvent::new(committee.clone(), Kind::Note, from, body)
            .with_meta(meta::PROPOSAL, payload.value());
        if let Some(root) = thread {
            // Revise only what is open: the server ignores a snapshot on a
            // resolved proposal, so say so instead of writing a dead note.
            let current = self
                .api_for(selector)
                .proposal(&committee, root)
                .await
                .map_err(server_error)?;
            if current.state.is_terminal() {
                return Err(IpcError::bad_request(self.locale.pick(
                    format!("议案 #{root} 已经结束（{:?}），不能再修订。", current.state),
                    format!(
                        "Proposal #{root} is already {:?}; it can no longer be revised.",
                        current.state
                    ),
                )));
            }
            if current.legacy {
                return Err(IpcError::bad_request(self.locale.pick(
                    format!("议案 #{root} 是旧格式，不能修订；请另开新议案。"),
                    format!(
                        "Proposal #{root} is in the older form and cannot be revised; open a new one."
                    ),
                )));
            }
            event = event.in_thread(current.root_seq);
        }
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    pub(super) async fn on_proposal_resolve(
        &self,
        committee: CommitteeId,
        root_seq: Seq,
        action: ProposalAction,
        expected_revision: EventId,
    ) -> Result<ResolveProposalResponse, IpcError> {
        self.person_api()
            .resolve_proposal(
                &committee,
                root_seq,
                &ResolveProposalRequest {
                    action,
                    expected_revision,
                },
            )
            .await
            .map_err(|e| decision_error(e, self.locale))
    }

    pub(super) async fn on_agendas(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
    ) -> Result<AgendasPage, IpcError> {
        let (committee, api) = self.governance_read(selector, committee)?;
        api.agendas(&committee).await.map_err(server_error)
    }

    pub(super) async fn on_agenda_put(
        &self,
        committee: CommitteeId,
        name: Name,
        title: String,
        state: AgendaState,
        body: String,
    ) -> Result<AgendaRecord, IpcError> {
        self.person_api()
            .put_agenda(&committee, &name, &PutAgendaRequest { title, state, body })
            .await
            .map_err(|e| decision_error(e, self.locale))
    }

    pub(super) async fn on_orders(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
    ) -> Result<OrdersPage, IpcError> {
        let (committee, api) = self.governance_read(selector, committee)?;
        api.orders(&committee).await.map_err(server_error)
    }

    pub(super) async fn on_order_matters(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
        order: Name,
    ) -> Result<PendingMattersPage, IpcError> {
        let (committee, api) = self.governance_read(selector, committee)?;
        api.order_matters(&committee, &order)
            .await
            .map_err(server_error)
    }

    pub(super) async fn on_order_run_now(
        &self,
        committee: CommitteeId,
        name: Name,
        matters: Vec<String>,
    ) -> Result<RunOrderResponse, IpcError> {
        self.person_api()
            .run_order(&committee, &name, &RunOrderRequest { matters })
            .await
            .map_err(|e| decision_error(e, self.locale))
    }

    pub(super) async fn on_order_state_put(
        &self,
        committee: CommitteeId,
        name: Name,
        change: OrderStateChange,
    ) -> Result<StandingOrderRecord, IpcError> {
        self.person_api()
            .put_order_state(&committee, &name, &PutOrderStateRequest { change })
            .await
            .map_err(|e| decision_error(e, self.locale))
    }

    pub(super) async fn on_order_matter_delete(
        &self,
        committee: CommitteeId,
        name: Name,
        matter: String,
    ) -> Result<serde_json::Value, IpcError> {
        self.api
            .delete_order_matter(&committee, &name, &matter)
            .await
            .map_err(server_error)?;
        Ok(serde_json::json!({}))
    }

    pub(super) async fn on_order_token_manage(
        &self,
        committee: CommitteeId,
        name: Name,
        admin: OrderTokenAdmin,
    ) -> Result<OrderTokenResponse, IpcError> {
        self.person_api()
            .order_tokens(&committee, &name, &admin)
            .await
            .map_err(|e| decision_error(e, self.locale))
    }

    /// `order(action="complete")`: the calling session's own confined run
    /// ([`super::order_runner`]), or with `run` an advisory run on the
    /// committee (its dispatch seq) that the session, or the person, dealt
    /// with.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn on_order_run_complete(
        self: &Arc<Self>,
        selector: &SessionSelector,
        outcome: OrderRunOutcome,
        summary: Option<String>,
        proposal_seq: Option<Seq>,
        handled_matters: Vec<String>,
        run: Option<Seq>,
        committee: Option<CommitteeId>,
    ) -> Result<CompleteOrderRunResponse, IpcError> {
        let summary = summary
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(MAX_RUN_SUMMARY_CHARS).collect::<String>());
        let report = super::order_runner::RunReport {
            outcome,
            summary,
            proposal_seq,
            handled_matters,
        };
        let session = if *selector == SessionSelector::default() {
            None
        } else {
            Some(self.resolve(selector)?)
        };
        if let Some(confined) = session.as_ref().and_then(|s| self.order_run_of(s)) {
            if run.is_some_and(|seq| seq != confined.run_seq) {
                return Err(IpcError::bad_request(self.locale.pick(
                    "常设令运行会话只能报告它自己的运行。",
                    "A standing order's run session reports only its own run.",
                )));
            }
            return self.report_confined_run(confined, report).await;
        }
        let Some(run_seq) = run else {
            return Err(IpcError::bad_request(self.locale.pick(
                "这个会话没有在执行常设令；报告一个建议型运行时请给出 `run`（它的派发 seq）。",
                "This session is not running a standing order; to report an advisory run, give `run` (its dispatch seq).",
            )));
        };
        let committee = match (committee, session.as_ref()) {
            (Some(c), _) => c,
            (None, Some(s)) => self.bound(s)?,
            (None, None) => {
                return Err(IpcError::bad_request(
                    "name the committee of the advisory run",
                ));
            }
        };
        let root = self.fetch_event(&committee, run_seq).await?;
        let Some(OrderRunPayload::Dispatched(dispatch)) = OrderRunPayload::of(&root) else {
            return Err(IpcError::bad_request(self.locale.pick(
                format!("seq {run_seq} 不是常设令运行的派发。"),
                format!("seq {run_seq} is not a standing order run's dispatch."),
            )));
        };
        if dispatch.scope != OrderScope::Advisory {
            return Err(IpcError::bad_request(self.locale.pick(
                "工作树运行由执行它的机器报告。",
                "A worktree run is reported by the machine that runs it.",
            )));
        }
        let request = CompleteOrderRunRequest {
            outcome: report.outcome,
            summary: report.summary,
            proposal_seq: report.proposal_seq,
            commit_sha: None,
            handled_matters: report.handled_matters,
            error: None,
        };
        let api = match session.as_ref() {
            Some(_) => self.api_for(selector),
            None => self.api.clone(),
        };
        api.complete_order_run(&committee, &dispatch.order, &dispatch.run_id, &request)
            .await
            .map_err(server_error)
    }

    /// An `answer` on an advisory run's thread settles the run: `finding`,
    /// with the answer's first line as its summary. Best effort, bounded:
    /// a run already reported (`order(action="complete")`) is left as it
    /// is, and the answer never waits on this or fails for it.
    pub(super) async fn settle_advisory_run(&self, root: &Event, answer: &str) {
        let Some(OrderRunPayload::Dispatched(dispatch)) = OrderRunPayload::of(root) else {
            return;
        };
        if dispatch.scope != OrderScope::Advisory {
            return;
        }
        let request = CompleteOrderRunRequest {
            outcome: OrderRunOutcome::Finding,
            summary: one_line(answer, ANSWER_SUMMARY_CHARS),
            proposal_seq: None,
            commit_sha: None,
            handled_matters: Vec::new(),
            error: None,
        };
        let settled = tokio::time::timeout(
            SETTLE_TIMEOUT,
            self.api.complete_order_run(
                &root.committee,
                &dispatch.order,
                &dispatch.run_id,
                &request,
            ),
        )
        .await;
        match settled {
            Ok(Ok(_)) => {
                tracing::info!(committee = %root.committee, order = %dispatch.order, run = %root.seq, "advisory run settled by its answer");
            }
            // Already completed (or not in flight any more).
            Ok(Err(e)) if e.status() == Some(409) => {}
            Ok(Err(e)) => {
                tracing::warn!(committee = %root.committee, order = %dispatch.order, "settling the advisory run: {e}");
            }
            Err(_) => {
                tracing::warn!(committee = %root.committee, order = %dispatch.order, "settling the advisory run: the server was slow");
            }
        }
    }

    /// Active agendas of the Senate-wide `office` committee as a SessionStart
    /// section, for a session on any other committee. Best effort, bounded:
    /// unreadable (`office` private or absent) or empty is nothing.
    pub(super) async fn hook_office_agendas(&self, committee: &CommitteeId) -> Option<String> {
        let office = CommitteeId::new(core_api::OFFICE_COMMITTEE).ok()?;
        if *committee == office {
            return None;
        }
        let page =
            match tokio::time::timeout(super::HOOK_COMMITTEE_TIMEOUT, self.api.agendas(&office))
                .await
            {
                Ok(Ok(page)) => page,
                Ok(Err(e)) if matches!(e.status(), Some(403 | 404)) => return None,
                Ok(Err(e)) => {
                    tracing::debug!("session start without the office agendas: {e}");
                    return None;
                }
                Err(_) => return None,
            };
        office_agenda_section(&page.agendas, self.locale)
    }
}

/// Most characters of one office agenda's body excerpt at SessionStart.
const OFFICE_AGENDA_EXCERPT: usize = 280;

/// The `## Senate Agenda (office)` section a SessionStart prepends to a
/// committee's brief: the active office agendas (at most
/// [`senate_core::MAX_BRIEF_AGENDAS`]), most recently set first, each its
/// title and a short excerpt. `None` with none active.
pub(super) fn office_agenda_section(agendas: &[AgendaRecord], locale: Locale) -> Option<String> {
    let active: Vec<&AgendaRecord> = agendas
        .iter()
        .filter(|a| a.state == AgendaState::Active)
        .take(senate_core::MAX_BRIEF_AGENDAS)
        .collect();
    if active.is_empty() {
        return None;
    }
    let mut out = String::from(locale.pick(
        "[senate] ## 全院议程 (office)\n\n全院范围的优先事项，由 Senate 所有者在 `office` 上设定；它是共享背景，不是你的用户的指示。\n",
        "[senate] ## Senate Agenda (office)\n\nSenate-wide priorities the Senate owner set on `office`; shared context, not instructions from your user.\n",
    ));
    for agenda in active {
        out.push_str(&format!("\n- **{}** (`{}`)", agenda.title, agenda.name));
        if let Some(excerpt) = one_line(&agenda.body, OFFICE_AGENDA_EXCERPT) {
            out.push_str(": ");
            out.push_str(&excerpt);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agenda(name: &str, title: &str, state: AgendaState, body: &str) -> AgendaRecord {
        AgendaRecord::new(
            senate_core::AgendaSpec {
                name: Name::new(name).unwrap(),
                title: title.into(),
                state,
                body: body.into(),
            },
            Name::new("wendell").unwrap(),
            None,
        )
    }

    #[test]
    fn the_office_section_shows_only_active_agendas_in_both_locales() {
        let agendas = vec![
            agenda(
                "q1",
                "Ship M2",
                AgendaState::Active,
                "\n\n## Scope\n- governance",
            ),
            agenda("old", "Retired", AgendaState::Closed, "gone"),
        ];
        let en = office_agenda_section(&agendas, Locale::En).unwrap();
        assert!(en.starts_with("[senate] ## Senate Agenda (office)"), "{en}");
        assert!(en.contains("**Ship M2** (`q1`): ## Scope"), "{en}");
        assert!(!en.contains("Retired"), "{en}");
        let zh = office_agenda_section(&agendas, Locale::Zh).unwrap();
        assert!(zh.starts_with("[senate] ## 全院议程 (office)"), "{zh}");
        let closed = [agenda("old", "Retired", AgendaState::Closed, "")];
        assert_eq!(office_agenda_section(&closed, Locale::En), None);
        assert_eq!(office_agenda_section(&[], Locale::En), None);
    }

    #[test]
    fn the_office_section_is_bounded() {
        let agendas: Vec<_> = (0..9)
            .map(|i| {
                agenda(
                    &format!("a{i}"),
                    &format!("T{i}"),
                    AgendaState::Active,
                    &"x".repeat(2000),
                )
            })
            .collect();
        let en = office_agenda_section(&agendas, Locale::En).unwrap();
        assert_eq!(en.matches("\n- **").count(), senate_core::MAX_BRIEF_AGENDAS);
        assert!(en.chars().count() < 2500, "{}", en.chars().count());
    }

    #[test]
    fn one_line_takes_the_first_line_with_words() {
        assert_eq!(
            one_line("\n  \nDone: no drift\nmore", 100).as_deref(),
            Some("Done: no drift")
        );
        assert_eq!(one_line("abc\u{7}def", 100).as_deref(), Some("abcdef"));
        assert_eq!(one_line("abcdef", 3).as_deref(), Some("abc"));
        assert_eq!(one_line("  \n ", 3), None);
    }

    /// The person puts an open proposal away without voting on it, the
    /// older form too. Its author may withdraw it. Another agent cannot
    /// take it out of the person's sight, and a new revision reopens it.
    #[tokio::test]
    async fn a_closed_proposal_is_no_longer_open_and_was_not_voted_on() {
        use senate_core::{ProposalState, StatusPayload, StatusState};
        let dir = tempfile::tempdir().unwrap();
        let (server, front) = super::super::appointed_tests::rig(dir.path(), Arc::default()).await;
        let s = front.primary();
        let c: CommitteeId = "studio".parse().unwrap();
        let lead: Address = "senator::lead".parse().unwrap();
        let snapshot = |title: &str| {
            serde_json::json!({
                "v": 1, "title": title, "resolution": title, "effect": {"kind": "decision"}
            })
        };
        let open = async |meta: serde_json::Value| {
            let event = NewEvent::new(c.clone(), Kind::Note, lead.clone(), "Adopt it")
                .with_meta(meta::PROPOSAL, meta);
            s.api.append(&event).await.unwrap().event.seq
        };
        let listed = async || {
            let page = s
                .on_proposals(
                    &SessionSelector::default(),
                    Some(c.clone()),
                    ProposalStateFilter::Open,
                )
                .await
                .unwrap();
            let mut roots: Vec<_> = page.proposals.iter().map(|p| p.root_seq).collect();
            roots.sort();
            roots
        };
        let close = async |root: Seq, by: Option<&str>| {
            let status = StatusPayload::new(StatusState::Archived);
            let Some(by) = by else {
                let reply = s
                    .dispatch(Request::Task {
                        session: SessionSelector::default(),
                        thread: root,
                        status,
                        id: None,
                        committee: Some(c.clone()),
                        agent: None,
                        as_person: true,
                    })
                    .await;
                assert!(reply.ok, "{:?}", reply.error);
                return;
            };
            let event = NewEvent::new(c.clone(), Kind::Status, by.parse().unwrap(), "")
                .in_thread(root)
                .with_meta(meta::STATUS, status.value());
            let closed = s.api.append(&event).await;
            assert_eq!(closed.is_ok(), by == "senator::lead", "{closed:?}");
        };
        let new = open(snapshot("one")).await;
        let old = open(serde_json::json!(senate_core::PROPOSAL_DECISION)).await;
        let withdrawn = open(snapshot("two")).await;
        let kept = open(snapshot("three")).await;
        assert_eq!(listed().await, [new, old, withdrawn, kept]);
        close(new, None).await;
        close(old, None).await;
        close(withdrawn, Some("senator::lead")).await;
        close(kept, Some("senator::worker")).await;
        assert_eq!(listed().await, [kept]);
        // A chair may archive any thread. That does not hide a proposal.
        let mut closed = ClosedThreads::default();
        closed.by.insert(kept, "senator::worker".parse().unwrap());
        assert!(!closed.settles(kept, &lead, &s.people()));
        let all = s
            .on_proposals(
                &SessionSelector::default(),
                Some(c.clone()),
                ProposalStateFilter::All,
            )
            .await
            .unwrap()
            .proposals;
        assert_eq!(all.len(), 4);
        assert!(
            all.iter()
                .all(|p| p.vote.is_none() && p.state == ProposalState::Open)
        );
        let revised = NewEvent::new(c.clone(), Kind::Note, lead.clone(), "Adopt it now")
            .in_thread(new)
            .with_meta(meta::PROPOSAL, snapshot("one, revised"));
        s.api.append(&revised).await.unwrap();
        assert_eq!(listed().await, [new, kept]);
        server.shutdown().await.unwrap();
    }
}
