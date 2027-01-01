//! Reads the app makes on demand and shows as they come back, outside the
//! [`crate::state::AppState`] snapshot: one thread's events. Like the
//! snapshot, every sentence is written in the app's language and every id
//! as a bracketed mention.

use std::time::SystemTime;

use senate_core::{Address, Event, Locale, Name};
use senate_machine::ipc::{DeskItemDetail, DeskOutcome, ThreadReply};

use crate::state::{ArtifactItem, ConferenceSummaryView, conference_summary_view};
use crate::text;

/// A multi-party conference room and its isolated room transcript.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ConferenceDetailView {
    pub summary: ConferenceSummaryView,
    pub events: Vec<ThreadEvent>,
}

pub(crate) fn conference_detail_view(
    detail: senate_core::ConferenceDetail,
    person: Option<&Name>,
    aliases: Option<&senate_core::alias::KnownAliases>,
    locale: Locale,
) -> ConferenceDetailView {
    let me = person.map(Address::senior);
    let mut events = thread_events(&detail.events, me.as_ref(), locale);
    // A senator is named by the seat it posted from (`commons::main`),
    // looked up on that seat's committee, not on the room's own stream;
    // its role and full id go beside it. Everyone else keeps their byline.
    for event in &mut events {
        let Some(source) = detail.events.iter().find(|e| e.seq.0 == event.seq) else {
            continue;
        };
        let author = senate_machine::conference_author::conference_author(
            source,
            &detail.summary,
            aliases,
            locale,
        );
        if let Some(id) = author.id {
            event.by = author.label;
            event.by_role = author.role;
            event.by_id = Some(id);
        }
    }
    ConferenceDetailView {
        summary: conference_summary_view(&detail.summary, locale),
        events,
    }
}

/// One thread, root first.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ThreadView {
    pub committee: String,
    /// The root's seq.
    pub root: u64,
    /// Its title, as its task board folds it (else the root's first line):
    /// what the page heads with when the thread is not in the inbox.
    pub title: String,
    /// Its state (`processing`, `suspended`, `active`, `archived`) and
    /// that in words, when it is a task thread.
    pub state: Option<String>,
    pub state_label: Option<String>,
    /// Somebody closed it. One that is `archived` without this closed by
    /// itself: the next word in it brings it back.
    #[uniffi(default = false)]
    pub closed: bool,
    /// What kind its root is, in words.
    pub kind_label: String,
    pub phase: Option<String>,
    pub artifacts: Vec<ArtifactItem>,
    pub next_owner: Option<String>,
    pub awaiting_acceptance: bool,
    pub events: Vec<ThreadEvent>,
    /// When its root is a request to one senator: where it stands on
    /// execution, and what the person decides on
    /// ([`crate::ffi::AppCore::decide_execution`]).
    #[uniffi(default = None)]
    pub execution: Option<crate::execution::ExecutionRequest>,
}

/// One event in a thread.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ThreadEvent {
    pub seq: u64,
    /// The wire spelling (`question`, `answer`, `status`).
    pub kind: String,
    pub kind_label: String,
    /// Who wrote it, as shown to people (`[speaker::claude] takeover`).
    /// For words the Speaker's office carried (a request it forwarded from
    /// another committee, an answer it relayed back), whose words they
    /// are: the asker there, or who answered; `via` says how they came.
    pub by: String,
    /// How the office carried them and who acted for it, when `by` is not
    /// the office: `forwarded from commons #109 by the Speaker's desk
    /// ([senator::wendell])`. The stored event is unchanged: it is still
    /// `from` the Speaker.
    pub via: Option<String>,
    /// Who it was addressed to.
    pub to: Vec<String>,
    /// What was said, as written.
    pub body: String,
    pub at: SystemTime,
    /// The person wrote it (`senator::<person>`): the app's own side.
    pub mine: bool,
    /// A task status (`kind` `status`): what it says, as one activity line.
    pub status: Option<StatusLine>,
    /// Execution authorization provenance badge (`meta::EXECUTION_AUTH`), when carried.
    pub execution_auth_badge: Option<String>,
    /// Execution authorization wire mode (`"direct"` or `"secretary_proxy"`).
    pub execution_auth_mode: Option<String>,
    /// In a conference room: the author's full address
    /// (`senator::claude-5506523e-1ad2-…`) when `by` is its seat's label or
    /// short id, for a tooltip.
    #[uniffi(default = None)]
    pub by_id: Option<String>,
    /// In a conference room: what the author's seat says of them, in the
    /// app's language (`chair`, `delegate`, `commons delegate`).
    #[uniffi(default = None)]
    pub by_role: Option<String>,
}

/// A task status in a thread, as a compact activity line: the state in
/// words with the task's title ("working on it — Wait for startup seat
/// reports"), the checklist when it gives one, its links.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct StatusLine {
    /// `processing`, `active`, `suspended`, `archived`.
    pub state: String,
    /// The line: the state in words, then the title. One line, whatever
    /// the status said at length (that is `reason`).
    pub line: String,
    /// Why, in full and as written (Markdown, newlines kept): an
    /// escalation's or a suspension's reason, shown under the line and
    /// rendered like any message body.
    pub reason: Option<String>,
    pub steps: Vec<StatusStep>,
    pub links: Vec<StatusLink>,
    pub phase: Option<String>,
    pub artifacts: Vec<ArtifactItem>,
    pub next_owner: Option<String>,
    pub awaiting_acceptance: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct StatusStep {
    pub label: String,
    pub done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct StatusLink {
    pub label: String,
    pub url: String,
}

/// What the person may do with a desk item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum DeskAction {
    /// Deliver it and let both committees work together until its task ends.
    ForwardForTask,
    Forward,
    ForwardAndAuthorize,
    Refuse,
    Answer,
    Close,
}

impl From<senate_machine::ipc::DeskAction> for DeskAction {
    fn from(action: senate_machine::ipc::DeskAction) -> Self {
        use senate_machine::ipc::DeskAction as A;
        match action {
            A::Forward => Self::Forward,
            A::ForwardAndAuthorize => Self::ForwardAndAuthorize,
            A::Refuse => Self::Refuse,
            A::Answer => Self::Answer,
            A::Close => Self::Close,
        }
    }
}

/// A decision on a desk item ([`crate::ffi::AppCore::desk_decide`]).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum DeskChoice {
    ForwardForTask,
    Forward,
    ForwardAndAuthorize {
        note: Option<String>,
    },
    Refuse {
        reason: String,
    },
    /// Answer as the Speaker (Markdown).
    Answer {
        body: String,
    },
    /// Close it with no answer, saying why when given.
    Close {
        reason: Option<String>,
    },
}

impl From<DeskChoice> for senate_machine::ipc::DeskDecision {
    fn from(choice: DeskChoice) -> Self {
        match choice {
            DeskChoice::ForwardForTask => Self::ForwardForTask,
            DeskChoice::Forward => Self::Forward,
            DeskChoice::ForwardAndAuthorize { note } => Self::ForwardAndAuthorize { note },
            DeskChoice::Refuse { reason } => Self::Refuse { reason },
            DeskChoice::Answer { body } => Self::Answer { body },
            DeskChoice::Close { reason } => Self::Close { reason },
        }
    }
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DeskItemView {
    pub event_id: String,
    pub item: ThreadEvent,
    pub thread: ThreadView,
    pub origin: Option<String>,
    pub destination: Option<String>,
    pub destination_label: Option<String>,
    pub blocked: Option<String>,
    /// Exactly what this person may do with it now.
    pub actions: Vec<DeskAction>,
    /// When nobody here can act: on whom or what it waits.
    pub waits_on: Option<String>,
}

/// Which decision a [`DeskOutcomeView`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum DeskOutcomeKind {
    Delivered,
    Refused,
    Answered,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DeskOutcomeView {
    pub kind: DeskOutcomeKind,
    /// Kept for older callers: `kind == Delivered`.
    pub delivered: bool,
    /// Where it went (delivered or refused); empty for an answer or close.
    pub destination: String,
    pub destination_label: String,
    pub committee: String,
    pub seq: u64,
    /// Why it was closed, when said.
    pub reason: Option<String>,
}

impl DeskOutcomeView {
    pub(crate) fn new(value: DeskOutcome, locale: Locale) -> Self {
        let (kind, destination, committee, seq, reason) = match value {
            DeskOutcome::Delivered {
                destination,
                committee,
                seq,
                ..
            } => (
                DeskOutcomeKind::Delivered,
                destination,
                committee,
                seq,
                None,
            ),
            DeskOutcome::Refused {
                destination,
                committee,
                seq,
            } => (DeskOutcomeKind::Refused, destination, committee, seq, None),
            DeskOutcome::Answered { committee, seq } => (
                DeskOutcomeKind::Answered,
                String::new(),
                committee,
                seq,
                None,
            ),
            DeskOutcome::Closed {
                committee,
                seq,
                reason,
            } => (
                DeskOutcomeKind::Closed,
                String::new(),
                committee,
                seq,
                reason,
            ),
        };
        Self {
            destination_label: if destination.is_empty() {
                String::new()
            } else {
                crate::names::current().desk_destination(&destination, locale)
            },
            kind,
            delivered: kind == DeskOutcomeKind::Delivered,
            destination,
            committee: committee.to_string(),
            seq: seq.0,
            reason,
        }
    }
}

pub(crate) fn desk_item_view(
    detail: DeskItemDetail,
    person: Option<&Name>,
    locale: Locale,
) -> DeskItemView {
    let me = person.map(Address::senior);
    DeskItemView {
        event_id: detail.item.id.to_string(),
        item: desk_message(&detail.item, me.as_ref(), locale),
        thread: thread_view(
            ThreadReply {
                handoff: None,
                state: None,
                committee: detail.item.committee,
                root: detail.item.thread.unwrap_or(detail.item.seq),
                events: detail.events,
            },
            person,
            locale,
        ),
        origin: detail
            .origin
            .as_deref()
            .map(|raw| crate::names::current().desk_origin(raw, locale)),
        destination_label: detail
            .destination
            .as_deref()
            .map(|raw| crate::names::current().desk_destination(raw, locale)),
        destination: detail.destination,
        blocked: detail.blocked,
        actions: detail
            .for_task
            .then_some(DeskAction::ForwardForTask)
            .into_iter()
            .chain(detail.actions.into_iter().map(DeskAction::from))
            .collect(),
        waits_on: detail.waits_on,
    }
}

/// The message a desk item is about: a question inside a task is a status that
/// says it as its reason.
fn desk_message(e: &Event, me: Option<&Address>, locale: Locale) -> ThreadEvent {
    let mut shown = thread_event(e, me, locale);
    if e.kind == senate_core::Kind::Status {
        shown.body = senate_machine::format::words(e).into_owned();
        shown.kind_label = text::kind(locale, &senate_core::Kind::Question);
    }
    shown
}

pub(crate) fn thread_view(reply: ThreadReply, person: Option<&Name>, locale: Locale) -> ThreadView {
    let me = person.map(Address::senior);
    let people = crate::names::current().people.clone();
    let mut board = senate_core::TaskBoard::with_discussions(people);
    for e in &reply.events {
        board.observe(e);
    }
    let closed = board
        .committee_threads(None, true, None, usize::MAX)
        .iter()
        .any(|t| t.root == reply.root && t.state == senate_core::StatusState::Archived);
    // A task: a discussion is none.
    let summary = board.get(reply.root);
    let root = reply.events.iter().find(|e| e.seq == reply.root);
    // An older daemon leaves it to the log.
    let state = reply.state.or(summary.map(|t| t.state));
    ThreadView {
        title: summary.map_or_else(
            || {
                root.map(|e| e.body.lines().next().unwrap_or_default().trim().to_string())
                    .unwrap_or_default()
            },
            |t| t.title.clone(),
        ),
        state: state.as_ref().map(crate::state::wire),
        state_label: state.map(|state| text::state(locale, state).to_string()),
        closed,
        kind_label: root.map_or_else(String::new, |e| text::kind(locale, &e.kind)),
        committee: reply.committee.to_string(),
        root: reply.root.0,
        phase: summary.and_then(|t| t.phase.clone()),
        artifacts: summary.map_or_else(Vec::new, |t| crate::state::artifact_items(&t.artifacts)),
        next_owner: summary
            .and_then(|t| t.next_owner.as_ref())
            .map(Address::in_text),
        awaiting_acceptance: summary.is_some_and(|t| t.awaiting_acceptance),
        execution: crate::execution::request(&reply.events, reply.root, None, locale),
        events: thread_events(&reply.events, me.as_ref(), locale),
    }
}

/// The thread's events as the page shows them: a status that changes
/// nothing visible (the same state, title, checklist, links, escalation
/// and takeover as the status before it) is left out.
fn thread_events(events: &[Event], me: Option<&Address>, locale: Locale) -> Vec<ThreadEvent> {
    let mut shown = Vec::with_capacity(events.len());
    let mut task = Task::default();
    for e in events {
        if e.kind == senate_core::Kind::Status {
            let Some(payload) = senate_core::StatusPayload::of(e) else {
                // No status to read: nothing to show (never a bare "status").
                continue;
            };
            let next = task.after(&payload);
            if next == task {
                continue;
            }
            let mut event = thread_event(e, me, locale);
            let mut line = next.line(&payload, locale);
            if payload.state == senate_core::StatusState::Archived
                && e.meta.contains_key(senate_core::meta::HOSTED_APPROVAL)
                && let Some(reason) = payload.reason.as_deref()
            {
                line.line = reason.to_owned();
            }
            event.status = Some(line);
            task = next;
            shown.push(event);
        } else {
            shown.push(thread_event(e, me, locale));
        }
    }
    shown
}

/// What a thread's statuses have said so far: each field as the last
/// status that set it left it (a status's missing field is no change).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Task {
    state: Option<senate_core::StatusState>,
    title: Option<String>,
    steps: Vec<(String, bool)>,
    links: Vec<(String, String)>,
    phase: Option<String>,
    artifacts: Vec<(String, String)>,
    next_owner: Option<String>,
    awaiting_acceptance: bool,
    escalated_to: Option<String>,
    takeover: Option<String>,
}

impl Task {
    fn after(&self, s: &senate_core::StatusPayload) -> Self {
        let archives = s.state == senate_core::StatusState::Archived;
        let escalated_to = if s.withdraw {
            None
        } else {
            s.escalated_to
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| self.escalated_to.clone())
        };
        Self {
            state: Some(s.state),
            title: s.title.clone().or_else(|| self.title.clone()),
            steps: s.steps.as_ref().map_or_else(
                || self.steps.clone(),
                |steps| steps.iter().map(|x| (x.label.clone(), x.done)).collect(),
            ),
            links: s.links.as_ref().map_or_else(
                || self.links.clone(),
                |links| {
                    links
                        .iter()
                        .map(|x| (x.label.clone(), x.url.clone()))
                        .collect()
                },
            ),
            phase: s.phase.clone().or_else(|| self.phase.clone()),
            artifacts: if s.artifacts.is_empty() {
                self.artifacts.clone()
            } else {
                s.artifacts
                    .iter()
                    .map(|a| (a.label.clone(), a.value.clone()))
                    .collect()
            },
            next_owner: s
                .next_owner
                .as_ref()
                .map(Address::in_text)
                .or_else(|| self.next_owner.clone()),
            awaiting_acceptance: if archives {
                false
            } else if s.awaiting_acceptance {
                true
            } else if s.state == senate_core::StatusState::Processing && escalated_to.is_none() {
                false
            } else {
                self.awaiting_acceptance
            },
            escalated_to,
            takeover: s
                .takeover
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| self.takeover.clone()),
        }
    }

    /// This status, as its line: the state in words, then the title; the
    /// checklist and links as they now stand.
    fn line(&self, s: &senate_core::StatusPayload, locale: Locale) -> StatusLine {
        use senate_core::StatusState as S;
        let words = match (s.state, s.takeover.as_ref(), s.escalated_to.as_ref()) {
            (_, Some(who), _) => {
                locale.pick(format!("由 {who} 接手"), format!("taken over by {who}"))
            }
            (S::Suspended, None, Some(who)) => {
                locale.pick(format!("等待 {who}"), format!("waiting on {who}"))
            }
            (S::Suspended, None, None) => locale.pick("已暂停", "suspended").to_string(),
            (S::Processing, ..) => locale.pick("处理中", "working on it").to_string(),
            (S::Active, ..) => locale.pick("未关闭", "active").to_string(),
            (S::Archived, ..) => locale.pick("已归档", "archived").to_string(),
        };
        let line = match self.title.as_deref().filter(|t| !t.trim().is_empty()) {
            Some(title) => format!("{words} — {title}"),
            None => words,
        };
        let reason = s
            .reason
            .as_deref()
            .filter(|r| !r.trim().is_empty() && s.takeover.is_none())
            .filter(|_| matches!(s.state, S::Suspended))
            .map(str::to_owned);
        StatusLine {
            state: s.state.as_str().to_string(),
            line,
            reason,
            steps: self
                .steps
                .iter()
                .map(|(label, done)| StatusStep {
                    label: label.clone(),
                    done: *done,
                })
                .collect(),
            links: self
                .links
                .iter()
                .map(|(label, url)| StatusLink {
                    label: label.clone(),
                    url: url.clone(),
                })
                .collect(),
            phase: self.phase.clone(),
            artifacts: self
                .artifacts
                .iter()
                .map(|(label, value)| ArtifactItem {
                    label: label.clone(),
                    value: value.clone(),
                })
                .collect(),
            next_owner: self.next_owner.clone(),
            awaiting_acceptance: self.awaiting_acceptance,
        }
    }
}

fn committee_origin_attribution(e: &Event, locale: Locale) -> Option<(String, Option<String>)> {
    if e.from != Address::Committee {
        return None;
    }
    if let Some(by) = e
        .meta
        .get(senate_core::meta::ANSWERED_BY)
        .and_then(serde_json::Value::as_str)
    {
        let author = by
            .parse::<senate_core::Locator>()
            .map_or_else(|_| format!("[{by}]"), |l| l.in_text());
        return Some((author, None));
    }
    let origin = senate_core::Origin::of(e)?;
    let via = origin.locator.committee().map(|committee| match locale {
        Locale::Zh => format!("来自 {committee} #{}", origin.thread.0),
        Locale::En => format!("from {committee} #{}", origin.thread.0),
    });
    Some((origin.locator.in_text(), via))
}

pub(crate) fn thread_event(e: &Event, me: Option<&Address>, locale: Locale) -> ThreadEvent {
    let carried = e.carried();
    let committee_origin = if carried.is_none() {
        committee_origin_attribution(e, locale)
    } else {
        None
    };
    let execution_auth = carried
        .as_ref()
        .and_then(|c| c.execution_auth.as_ref())
        .cloned()
        // Display even an unknown stamp. Execution decisions use Payload::of.
        .or_else(|| {
            serde_json::from_value(e.meta.get(senate_core::meta::EXECUTION_AUTH)?.clone()).ok()
        });
    let (by, via) = if let Some(c) = carried {
        (c.author.clone(), Some(c.line(locale)))
    } else if let Some((author, via)) = committee_origin {
        (author, via)
    } else {
        (e.byline(locale).unwrap_or_else(|| e.from.in_text()), None)
    };
    ThreadEvent {
        seq: e.seq.0,
        kind: e.kind.as_str().to_string(),
        kind_label: text::kind(locale, &e.kind),
        by,
        via,
        to: e.to.iter().map(Address::in_text).collect(),
        body: e.body.clone(),
        at: e.ts.into(),
        mine: me.is_some_and(|m| *m == e.from && e.on_behalf_of.is_none()),
        status: None,
        execution_auth_badge: execution_auth.as_ref().map(|a| a.badge(locale)),
        execution_auth_mode: execution_auth.as_ref().map(|a| a.mode_wire().to_string()),
        by_id: None,
        by_role: None,
    }
}

/// Private cards beside the committee docket. A device showing a stale
/// prompt uses Show to retrieve the winner after it leaves List.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AppointmentChoice {
    ReviewRemoval {
        senator: String,
        committee: Option<String>,
    },
    List,
    Show {
        id: String,
    },
    Approve {
        id: String,
    },
    Refuse {
        id: String,
    },
    AllowRetry {
        id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AppointmentStatus {
    Open,
    Approved,
    Applied,
    Refused,
    Expired,
    SessionEnded,
    Superseded,
    GrantRefused,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AppointmentBy {
    Person {
        speaker: String,
        machine: Option<String>,
        presence_checked: bool,
    },
    Session {
        speaker: String,
        session_id: String,
        machine: String,
        incarnation: u64,
    },
}

impl From<senate_machine::ipc::AppointmentActor> for AppointmentBy {
    fn from(actor: senate_machine::ipc::AppointmentActor) -> Self {
        use senate_machine::ipc::AppointmentActor as A;
        match actor {
            A::Person {
                speaker,
                machine,
                presence_checked,
            } => Self::Person {
                speaker: speaker.to_string(),
                machine,
                presence_checked,
            },
            A::Session {
                speaker,
                session_id,
                machine,
                incarnation,
            } => Self::Session {
                speaker: speaker.to_string(),
                session_id,
                machine,
                incarnation,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AppointmentView {
    pub id: String,
    pub senator: String,
    pub session_id: String,
    pub machine: String,
    pub chair: bool,
    pub removal: bool,
    pub retained: Vec<String>,
    pub completed: Vec<String>,
    pub pending: Vec<String>,
    pub reason: Option<String>,
    pub committees: Vec<String>,
    pub question: String,
    /// Separate from the original question when a chair change supersedes it.
    pub chair_now: Option<String>,
    pub quoted_alias: Option<String>,
    pub quoted_note: Option<String>,
    pub recent_refusal: bool,
    pub expires_at: SystemTime,
    pub state: AppointmentStatus,
    pub decided_by: Option<AppointmentBy>,
    pub decided_at: Option<SystemTime>,
    pub retry_allowed_by: Option<AppointmentBy>,
}

impl From<senate_machine::ipc::AppointmentCard> for AppointmentView {
    fn from(c: senate_machine::ipc::AppointmentCard) -> Self {
        use senate_machine::ipc::AppointmentState as S;
        let state = match c.state {
            S::Open => AppointmentStatus::Open,
            S::Approved => AppointmentStatus::Approved,
            S::Applied => AppointmentStatus::Applied,
            S::Expired => AppointmentStatus::Expired,
            S::SessionEnded => AppointmentStatus::SessionEnded,
            S::Refused => AppointmentStatus::Refused,
            S::Superseded => AppointmentStatus::Superseded,
            S::GrantRefused => AppointmentStatus::GrantRefused,
        };
        Self {
            id: c.id.to_string(),
            senator: c.senator.to_string(),
            session_id: c.session_id,
            machine: c.machine,
            chair: c.role == senate_machine::ipc::AppointmentRole::Chair,
            removal: c.removal,
            retained: c.retained.into_iter().map(|c| c.to_string()).collect(),
            completed: c.completed.into_iter().map(|c| c.to_string()).collect(),
            pending: c.pending.into_iter().map(|c| c.to_string()).collect(),
            reason: c.reason,
            committees: c.committees.into_iter().map(|c| c.to_string()).collect(),
            question: c.question,
            chair_now: c.chair_now,
            quoted_alias: c.quoted_alias,
            quoted_note: c.quoted_note,
            recent_refusal: c.recent_refusal,
            expires_at: c.expires_at.into(),
            state,
            decided_by: c.decided_by.map(Into::into),
            decided_at: c.decided_at.map(Into::into),
            retry_allowed_by: c.retry_allowed_by.map(Into::into),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use chrono::Utc;
    use senate_core::{CommitteeId, EventId, Kind, SenatorName, Seq};

    /// A question to an office is a status whose words are its reason.
    #[test]
    fn a_question_inside_a_task_is_shown_with_its_words() {
        let mut asks = senate_core::StatusPayload::new(senate_core::StatusState::Suspended);
        asks.waiting_on = Some(Address::Speaker);
        asks.reason = Some("Spend 20 dollars?".into());
        let item = senate_core::NewEvent::new(
            "payments".parse().unwrap(),
            Kind::Status,
            "senator::claude".parse().unwrap(),
            "",
        )
        .in_thread(Seq(3))
        .with_meta(senate_core::meta::STATUS, asks.value())
        .into_event(Seq(5), Utc::now());
        for locale in [Locale::En, Locale::Zh] {
            let shown = desk_message(&item, None, locale);
            assert_eq!(shown.body, "Spend 20 dollars?");
            let question = text::kind(locale, &Kind::Question);
            assert_eq!(shown.kind_label, question);
        }
    }

    fn event(seq: u64, kind: Kind, from: Address, body: &str) -> Event {
        Event {
            seq: Seq(seq),
            committee: CommitteeId::new("refund-v2").unwrap(),
            id: EventId::new(),
            ts: Utc::now(),
            kind,
            from,
            to: Vec::new(),
            thread: (seq != 1).then_some(Seq(1)),
            on_behalf_of: None,
            source: None,
            body: body.into(),
            refs: None,
            mirror: None,
            meta: Default::default(),
        }
    }

    #[test]
    fn cross_committee_note_attributes_origin_senator_instead_of_committee() {
        let mut note = event(1, Kind::Note, Address::Committee, "Stage 2 done");
        note.meta.insert(
            senate_core::meta::ORIGIN.into(),
            serde_json::json!({
                "locator": "/senate/dark-conclave::etch::senator::agy-1234",
                "thread": 68
            }),
        );
        let projected = thread_event(&note, None, Locale::En);
        assert_eq!(
            projected.by,
            "[/senate/dark-conclave::etch::senator::agy-1234]"
        );
        assert_eq!(projected.via.as_deref(), Some("from etch #68"));
    }

    #[test]
    fn a_thread_is_its_events_with_bylines_and_the_persons_own_marked() {
        let alice = Name::new("alice").unwrap();
        let claude: SenatorName = "claude".parse().unwrap();
        let reply = ThreadReply {
            handoff: None,
            state: None,
            committee: CommitteeId::new("refund-v2").unwrap(),
            root: Seq(1),
            events: vec![
                event(1, Kind::Question, Address::senator(&claude), "which env?"),
                event(2, Kind::Answer, Address::senior(&alice), "staging"),
            ],
        };
        let view = thread_view(reply, Some(&alice), Locale::En);
        assert_eq!(view.root, 1);
        assert_eq!(view.events.len(), 2);
        assert_eq!(view.events[0].by, "[senator::claude]");
        assert_eq!(view.events[0].kind_label, "question");
        assert!(!view.events[0].mine);
        assert!(view.events[1].mine);
        assert_eq!(view.events[1].body, "staging");

        let zh = thread_view(
            ThreadReply {
                handoff: None,
                state: None,
                committee: CommitteeId::new("refund-v2").unwrap(),
                root: Seq(1),
                events: vec![event(1, Kind::Question, Address::senator(&claude), "?")],
            },
            None,
            Locale::Zh,
        );
        assert_eq!(zh.events[0].kind_label, "问题");
    }

    fn status(seq: u64, from: Address, payload: &senate_core::StatusPayload) -> Event {
        let mut e = event(seq, Kind::Status, from, "");
        e.meta
            .insert(senate_core::StatusPayload::META_KEY.into(), payload.value());
        e
    }

    #[test]
    fn an_archived_approval_shows_why_the_wait_ended() {
        use senate_core::{StatusPayload, StatusState, meta};
        let by = Address::senator(&"claude".parse().unwrap());
        let question = event(1, Kind::Question, by.clone(), "waiting for permission");
        let reason = "The terminal prompt went away unanswered.";
        let mut payload = StatusPayload::new(StatusState::Archived);
        payload.reason = Some(reason.into());
        let mut archive = status(2, by, &payload);
        archive
            .meta
            .insert(meta::HOSTED_APPROVAL.into(), serde_json::json!(question.id));
        let events = thread_events(&[question, archive], None, Locale::En);
        let line = events[1].status.as_ref().unwrap();
        assert_eq!(line.state, "archived");
        assert_eq!(line.line, reason);
    }

    /// `senate#145`–`#147` as stored: a request the desk forwarded from
    /// commons (`from` the Speaker, wendell at the desk), the chair's
    /// escalation to wendell with a long Markdown reason, wendell's reply.
    fn forwarded_thread() -> Vec<Event> {
        use senate_core::{Origin, StatusPayload, StatusState, meta};
        let mut root = event(
            1,
            Kind::Request,
            Address::Speaker,
            "Please merge `feat/phase1-parent-memory` and publish a release.",
        );
        root.committee = CommitteeId::new("senate").unwrap();
        root.to = vec![Address::senator(&"agy-68aa".parse().unwrap())];
        let origin = Origin {
            locator: "/senate/dark-conclave::commons::senator::agy-442d"
                .parse()
                .unwrap(),
            thread: Seq(109),
        };
        root.meta.insert(meta::ORIGIN.into(), origin.value());
        root.meta
            .insert(meta::ACTED_BY.into(), serde_json::json!("wendell"));
        root.meta
            .insert(meta::DESK_PERSON.into(), serde_json::json!("wendell"));
        let mut esc = StatusPayload::new(StatusState::Suspended);
        esc.escalated_to = Some(Name::new("wendell").unwrap());
        esc.reason = Some(ESCALATION.into());
        let mut status = status(2, Address::senator(&"agy-68aa".parse().unwrap()), &esc);
        status.committee = root.committee.clone();
        let mut reply = event(
            3,
            Kind::Answer,
            Address::senior(&Name::new("wendell").unwrap()),
            "1. 0.14.3\n2. yes, main",
        );
        reply.committee = root.committee.clone();
        reply.to = vec![Address::Speaker];
        vec![root, status, reply]
    }

    const ESCALATION: &str = "Thread 145 asks to merge and publish.\n\n\
        Current state:\n- `main` is at `7af3c689`\n- **clean** tree\n\n\
        1. Version: `0.14.3`?\n2. Scope: release `main`?\n\
        <script>alert(1)</script> [docs](javascript:alert(1))";

    #[test]
    fn a_forwarded_request_is_its_askers_with_the_desk_that_carried_it() {
        let wendell = Name::new("wendell").unwrap();
        let events = forwarded_thread();
        let view = thread_view(
            ThreadReply {
                handoff: None,
                state: None,
                committee: CommitteeId::new("senate").unwrap(),
                root: Seq(1),
                events: events.clone(),
            },
            Some(&wendell),
            Locale::En,
        );
        let root = &view.events[0];
        assert_eq!(
            root.by, "[/senate/dark-conclave::commons::senator::agy-442d]",
            "the asker on commons, not the Speaker"
        );
        assert_eq!(
            root.via.as_deref(),
            Some("forwarded from commons #109 by the Speaker's desk ([senator::wendell])")
        );
        assert!(!root.mine, "wendell forwarded it; he did not write it");
        assert_eq!(root.body, events[0].body);
        // wendell's own reply is his, and nobody else's words.
        let reply = &view.events[2];
        assert!(reply.mine);
        assert_eq!(reply.via, None);
        assert_eq!(reply.by, "[senator::wendell]");
        // Nothing was rewritten: the stored root is still the office's.
        assert_eq!(events[0].from, Address::Speaker);

        let zh = thread_view(
            ThreadReply {
                handoff: None,
                state: None,
                committee: CommitteeId::new("senate").unwrap(),
                root: Seq(1),
                events,
            },
            Some(&wendell),
            Locale::Zh,
        );
        assert_eq!(
            zh.events[0].via.as_deref(),
            Some("由议长办公桌（[senator::wendell]）转自 commons #109")
        );
    }

    #[test]
    fn a_secretary_forwarding_with_a_persons_approval_names_both() {
        use senate_core::meta;
        let mut root = forwarded_thread().remove(0);
        root.meta
            .insert(meta::ACTED_BY.into(), serde_json::json!("claude"));
        let line = thread_event(&root, None, Locale::En).via.unwrap();
        assert_eq!(
            line,
            "forwarded from commons #109 by the Speaker's desk ([senator::claude], approved by \
             [senator::wendell])"
        );
    }

    #[test]
    fn a_relayed_answer_is_its_answerers_relayed_by_the_desk() {
        use senate_core::meta;
        // commons#111: the reply, back in the asking thread.
        let mut relay = event(2, Kind::Answer, Address::Speaker, "1. 0.14.3");
        relay.meta.insert(
            meta::ANSWERED_BY.into(),
            serde_json::json!("/senate/dark-conclave::senate::senator::wendell"),
        );
        relay
            .meta
            .insert(meta::ACTED_BY.into(), serde_json::json!("wendell"));
        let shown = thread_event(&relay, None, Locale::En);
        assert_eq!(
            shown.by,
            "[/senate/dark-conclave::senate::senator::wendell]"
        );
        assert_eq!(
            shown.via.as_deref(),
            Some("relayed back by the Speaker's desk ([senator::wendell])")
        );
    }

    #[test]
    fn only_the_office_carries_anothers_words() {
        use senate_core::meta;
        // An agent's event with the office's keys is shown as the agent's:
        // nobody is made to look like someone else.
        let claude = Address::senator(&"claude".parse().unwrap());
        let mut forged = forwarded_thread().remove(0);
        forged.from = claude.clone();
        let mut relay = event(2, Kind::Answer, claude, "yes");
        relay.meta.insert(
            meta::ANSWERED_BY.into(),
            serde_json::json!("/senate::senate::senator::wendell"),
        );
        for e in [forged, relay] {
            let shown = thread_event(&e, None, Locale::En);
            assert_eq!(shown.by, "[senator::claude]");
            assert_eq!(shown.via, None);
        }
        // The office's own words (a note, no origin) are the office's.
        let note = event(2, Kind::Note, Address::Speaker, "forwarded");
        let shown = thread_event(&note, None, Locale::En);
        assert_eq!(shown.by, "[speaker]");
        assert_eq!(shown.via, None);
    }

    #[test]
    fn an_escalations_reason_is_kept_whole_under_a_compact_line() {
        let events = thread_events(&forwarded_thread(), None, Locale::En);
        let line = events[1].status.as_ref().unwrap();
        assert_eq!(line.state, "suspended");
        assert_eq!(line.line, "waiting on wendell", "the chip is one line");
        assert!(!line.line.contains('\n'));
        assert_eq!(
            line.reason.as_deref(),
            Some(ESCALATION),
            "newlines, lists, code and bold as written"
        );
        let zh = thread_events(&forwarded_thread(), None, Locale::Zh);
        assert_eq!(zh[1].status.as_ref().unwrap().line, "等待 wendell");
        // Its Markdown is the message renderer's: structure kept, raw
        // HTML as text, the unsafe link not a link.
        use senate_markdown::{Color, Document, Format, RenderCache, Terminal};
        let doc = Document::parse(ESCALATION);
        let mut cache = RenderCache::new(Terminal::new(80, Color::None));
        cache.render_document(&doc, Format::Html, &mut String::new());
        let mut html = String::new();
        for entry in doc.blocks() {
            assert!(cache.write_block(entry.id, Format::Html, &mut html));
        }
        assert!(html.contains("<li>"), "{html}");
        assert!(html.contains("<strong>clean</strong>"), "{html}");
        assert!(html.contains("<code>7af3c689</code>"), "{html}");
        assert!(!html.contains("<script>"), "{html}");
        assert!(!html.contains("href=\"javascript:"), "{html}");
    }

    #[test]
    fn a_progress_status_has_no_reason_block() {
        use senate_core::{StatusPayload, StatusState};
        let by = Address::senator(&"claude".parse().unwrap());
        let mut p = StatusPayload::new(StatusState::Processing);
        p.title = Some("Release".into());
        p.reason = Some("ignored".into());
        let events = thread_events(
            &[event(1, Kind::Request, by.clone(), "go"), status(2, by, &p)],
            None,
            Locale::En,
        );
        let line = events[1].status.as_ref().unwrap();
        assert_eq!(line.line, "working on it — Release");
        assert_eq!(line.reason, None);
    }

    /// Thread 1565's shape: a request, then statuses from the agent working
    /// it, one of which repeats the one before.
    #[test]
    fn statuses_read_as_activity_lines_and_a_repeat_is_left_out() {
        use senate_core::{Link, StatusPayload, StatusState, Step};
        let agent: SenatorName = "announceseats".parse().unwrap();
        let alice = Name::new("alice").unwrap();
        let mut first = StatusPayload::new(StatusState::Processing);
        first.title = Some("Wait for startup seat reports".into());
        let same = StatusPayload::new(StatusState::Processing);
        let mut next = StatusPayload::new(StatusState::Processing);
        next.title = Some("Cover the uplink reconnect cycle".into());
        next.steps = Some(vec![
            Step {
                id: "a".into(),
                label: "Reproduce".into(),
                done: true,
            },
            Step {
                id: "b".into(),
                label: "Fix".into(),
                done: false,
            },
        ]);
        next.links = Some(vec![Link {
            label: "PR".into(),
            url: "https://example.test/pr/1".into(),
        }]);
        let mut waiting = StatusPayload::new(StatusState::Suspended);
        waiting.escalated_to = Some(alice.clone());
        waiting.reason = Some("which uplink to keep?".into());
        let mut taken = StatusPayload::new(StatusState::Active);
        taken.takeover = Some(alice.clone());
        let by = Address::senator(&agent);
        let reply = ThreadReply {
            handoff: None,
            state: None,
            committee: CommitteeId::new("refund-v2").unwrap(),
            root: Seq(1),
            events: vec![
                event(
                    1,
                    Kind::Request,
                    Address::senior(&alice),
                    "announce the seats",
                ),
                status(2, by.clone(), &first),
                status(3, by.clone(), &same),
                status(4, by.clone(), &next),
                status(5, by.clone(), &waiting),
                status(6, Address::senior(&alice), &taken),
            ],
        };
        let view = thread_view(reply, Some(&alice), Locale::En);
        let seqs: Vec<u64> = view.events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, [1, 2, 4, 5, 6], "the repeat (3) is left out");
        let line = |seq: u64| {
            view.events
                .iter()
                .find(|e| e.seq == seq)
                .unwrap()
                .status
                .clone()
                .unwrap()
        };
        assert_eq!(
            line(2).line,
            "working on it — Wait for startup seat reports"
        );
        assert!(line(2).steps.is_empty() && line(2).links.is_empty());
        assert_eq!(
            line(4).line,
            "working on it — Cover the uplink reconnect cycle"
        );
        assert_eq!(
            line(4).steps,
            [
                StatusStep {
                    label: "Reproduce".into(),
                    done: true
                },
                StatusStep {
                    label: "Fix".into(),
                    done: false
                },
            ]
        );
        assert_eq!(line(4).links[0].url, "https://example.test/pr/1");
        assert_eq!(line(5).state, "suspended");
        assert_eq!(
            line(5).line,
            "waiting on alice — Cover the uplink reconnect cycle"
        );
        assert_eq!(line(5).reason.as_deref(), Some("which uplink to keep?"));
        assert_eq!(line(6).reason, None, "a takeover is no reason to show");
        assert_eq!(
            line(6).line,
            "taken over by alice — Cover the uplink reconnect cycle"
        );
        assert!(view.events[0].status.is_none(), "a message is not a status");

        let zh = thread_view(
            ThreadReply {
                handoff: None,
                state: None,
                committee: CommitteeId::new("refund-v2").unwrap(),
                root: Seq(1),
                events: vec![
                    event(1, Kind::Request, Address::senior(&alice), "x"),
                    status(2, by, &first),
                ],
            },
            Some(&alice),
            Locale::Zh,
        );
        assert_eq!(
            zh.events[1].status.as_ref().unwrap().line,
            "处理中 — Wait for startup seat reports"
        );
    }

    /// The page says how the daemon has the thread stand. Only what somebody
    /// closed cannot be gone on with, be it a task or a discussion.
    #[test]
    fn a_thread_that_closed_by_itself_can_still_be_written_in() {
        use senate_core::{StatusPayload, StatusState};

        let agent = Address::senator(&"codex-one".parse().unwrap());
        let view = |reply: &ThreadReply| {
            let view = thread_view(reply.clone(), None, Locale::En);
            (view.state, view.closed)
        };
        let archived = || Some("archived".to_owned());
        for (kind, in_the_log) in [
            (Kind::Request, Some("active".to_owned())),
            (Kind::Note, None),
        ] {
            let mut root = event(1, kind, Address::Speaker, "Fix it");
            root.to = vec![agent.clone()];
            let answer = event(2, Kind::Answer, agent.clone(), "Done");
            let mut reply = ThreadReply {
                handoff: None,
                state: Some(StatusState::Archived),
                committee: CommitteeId::new("refund-v2").unwrap(),
                root: Seq(1),
                events: vec![root, answer],
            };
            assert_eq!(view(&reply), (archived(), false));
            // An older daemon says nothing: what the log has of a task is shown.
            reply.state = None;
            assert_eq!(view(&reply), (in_the_log, false));
            let mut closed = event(3, Kind::Status, agent.clone(), "");
            let payload = StatusPayload::new(StatusState::Archived).value();
            closed
                .meta
                .insert(senate_core::meta::STATUS.into(), payload);
            reply.events.push(closed);
            reply.state = Some(StatusState::Archived);
            assert_eq!(view(&reply), (archived(), true));
        }
    }

    /// A status event without a readable payload is not shown at all.
    #[test]
    fn a_status_without_a_payload_is_not_shown() {
        let agent: SenatorName = "announceseats".parse().unwrap();
        let reply = ThreadReply {
            handoff: None,
            state: None,
            committee: CommitteeId::new("refund-v2").unwrap(),
            root: Seq(1),
            events: vec![
                event(1, Kind::Request, Address::senator(&agent), "go"),
                event(2, Kind::Status, Address::senator(&agent), ""),
            ],
        };
        let view = thread_view(reply, None, Locale::En);
        assert_eq!(view.events.len(), 1);
    }

    #[test]
    fn thread_view_surfaces_execution_auth_provenance_badge_and_mode() {
        let alice = SenatorName::new(senate_core::Name::new("alice").unwrap());
        let bob = senate_core::Name::new("bob").unwrap();
        let origin = senate_core::Origin {
            locator: "/senate::commons::senator::bob".parse().unwrap(),
            thread: Seq(13),
        };
        let forwarded = Event {
            meta: [
                (senate_core::meta::ORIGIN.to_owned(), origin.value()),
                (
                    senate_core::meta::ACTED_BY.to_owned(),
                    serde_json::json!("alice"),
                ),
                (
                    senate_core::meta::EXECUTION_AUTH.to_owned(),
                    senate_core::ExecutionAuthPayload {
                        authorized_by: senate_core::Name::new("alice").unwrap(),
                        mode: senate_core::ExecutionAuthMode::Direct,
                        note: Some("in scope".into()),
                        target_event_id: None,
                    }
                    .value(),
                ),
            ]
            .into_iter()
            .collect(),
            ..event(10, Kind::Request, Address::Speaker, "Please ship it.")
        };
        let control = Event {
            meta: [
                (senate_core::meta::ORIGIN.to_owned(), origin.value()),
                (
                    senate_core::meta::ACTED_BY.to_owned(),
                    serde_json::json!("bob"),
                ),
            ]
            .into_iter()
            .collect(),
            ..event(11, Kind::Request, Address::Speaker, "Plain forward.")
        };
        let reply = ThreadReply {
            handoff: None,
            state: None,
            committee: CommitteeId::new("refund-v2").unwrap(),
            root: Seq(10),
            events: vec![forwarded, control],
        };
        let view = thread_view(reply, Some(&bob), Locale::En);
        assert_eq!(
            view.events[0].execution_auth_mode.as_deref(),
            Some("direct")
        );
        assert_eq!(
            view.events[0].execution_auth_badge.as_deref(),
            Some("authorized by [senator::alice]")
        );
        assert_eq!(view.events[1].execution_auth_mode, None);
        assert_eq!(view.events[1].execution_auth_badge, None);
        let _ = alice;
    }

    #[test]
    fn a_grant_in_an_already_forwarded_thread_shows_its_badge() {
        let root = event(10, Kind::Request, Address::Speaker, "Fix logging.");
        let grant = Event {
            thread: Some(Seq(10)),
            meta: [(
                senate_core::meta::EXECUTION_AUTH.to_owned(),
                senate_core::ExecutionAuthPayload {
                    authorized_by: senate_core::Name::new("alice").unwrap(),
                    mode: senate_core::ExecutionAuthMode::SecretaryProxy {
                        secretary: "claude".parse().unwrap(),
                    },
                    note: None,
                    target_event_id: Some(root.id.clone()),
                }
                .value(),
            )]
            .into_iter()
            .collect(),
            ..event(12, Kind::Note, Address::Speaker, "Now authorized.")
        };
        let reply = ThreadReply {
            handoff: None,
            state: None,
            committee: CommitteeId::new("senate").unwrap(),
            root: Seq(10),
            events: vec![root, grant],
        };
        let view = thread_view(reply, None, Locale::En);
        assert_eq!(view.events[0].execution_auth_badge, None);
        assert_eq!(
            view.events[1].execution_auth_mode.as_deref(),
            Some("secretary_proxy")
        );
        assert_eq!(
            view.events[1].execution_auth_badge.as_deref(),
            Some("authorized via secretary [senator::claude] under [senator::alice]'s proxy")
        );
    }

    #[test]
    fn a_conference_names_each_senator_by_its_seat_and_keeps_the_speaker() {
        const COMMONS: &str = "claude-5506523e-1ad2-4d3b-a28e-4422ace71a7b";
        const NEXT: &str = "codex-9f9f9f9f-0000-4000-8000-000000000000";
        let now = Utc::now();
        let senator = |name: &str| Address::Senator(name.parse().unwrap());
        // commons::chair was COMMONS's (it signed off); NEXT holds it now
        // and goes by `main` on commons.
        let seats = serde_json::json!([{
            "target": "commons::chair", "committee": "commons",
            "status": { "state": "seated", "participant": senator(NEXT) },
            "signoffs": [{ "stance": "approve", "by": senator(COMMONS), "updated_at": now }],
        }]);
        let summary: senate_core::ConferenceSummary = serde_json::from_value(serde_json::json!({
            "id": senate_core::ConferenceId::fresh(), "topic": "Conference fixes",
            "state": "in_session", "seats": seats, "convener": Address::Speaker,
            "floor": senate_core::FloorState::default(), "origin": "senate", "created_at": now,
        }))
        .unwrap();
        let events = vec![
            event(1, Kind::Note, senator(COMMONS), "Before the hand-over."),
            event(2, Kind::Note, senator(NEXT), "After the hand-over."),
            event(3, Kind::Note, Address::Speaker, "Noted."),
        ];
        let mut table = senate_core::alias::CommitteeAliases::new();
        table
            .set(
                &CommitteeId::new("commons").unwrap(),
                "main".parse().unwrap(),
                NEXT.parse().unwrap(),
            )
            .unwrap();
        let aliases = senate_core::alias::KnownAliases::Scoped(table);
        let detail = senate_core::ConferenceDetail { summary, events };
        let view = conference_detail_view(detail.clone(), None, Some(&aliases), Locale::En);
        let shown = view
            .events
            .iter()
            .map(|e| (e.by.as_str(), e.by_role.as_deref(), e.by_id.as_deref()))
            .collect::<Vec<_>>();
        let old = format!("senator::{COMMONS}");
        let new = format!("senator::{NEXT}");
        assert_eq!(
            shown,
            vec![
                ("claude-5506523e", Some("commons"), Some(old.as_str())),
                ("commons::main", Some("chair"), Some(new.as_str())),
                ("[speaker]", None, None),
            ]
        );
        // Without aliases: the short id with its committee, never the room's.
        let view = conference_detail_view(detail, None, None, Locale::Zh);
        assert_eq!(view.events[1].by, "codex-9f9f9f9f");
        assert_eq!(view.events[1].by_role.as_deref(), Some("commons 主席"));
    }
}

#[derive(uniffi::Record)]
pub struct SecretaryCoverage {
    pub senator: String,
    pub committees: Vec<String>,
    pub pending: Vec<String>,
}

#[derive(uniffi::Record)]
pub struct AppointmentOverview {
    pub key: String,
    pub machine: String,
    pub can_enable: bool,
    pub presence_required: bool,
    pub enabled: bool,
    pub pending: bool,
    pub scopes: Vec<SecretaryCoverage>,
}

#[derive(uniffi::Record)]
pub struct AppointmentReview {
    pub snapshot: String,
    pub pending: bool,
    pub enabled: bool,
    pub committees: Vec<CommitteeReview>,
    pub joints: Vec<String>,
}
#[derive(uniffi::Record)]
pub struct CommitteeReview {
    pub committee: String,
    pub chair: String,
    pub authority: String,
    pub secretaries: Vec<String>,
}

impl AppointmentReview {
    pub(crate) fn new(
        r: senate_machine::ipc::ChairReview,
        locale: Locale,
    ) -> Result<Self, serde_json::Error> {
        let snapshot = serde_json::to_string(&r)?;
        let committees = r
            .chairs
            .iter()
            .map(|info| CommitteeReview {
                committee: info.committee.to_string(),
                chair: r.chair_line(info, locale),
                authority: senate_machine::ipc::chair_authority(info, locale),
                secretaries: info
                    .secretaries
                    .iter()
                    .filter(|s| s.ended.is_none())
                    .map(|s| format!("{} · {} #{}", s.secretary, s.by, s.since))
                    .collect(),
            })
            .collect();
        let joints = r
            .joints
            .iter()
            .map(|j| {
                let m = &j.joint.mandate;
                format!(
                    "{} · {}",
                    m.name,
                    m.committees
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
            .collect();
        Ok(Self {
            snapshot,
            pending: r.pending,
            enabled: r.enabled,
            committees,
            joints,
        })
    }
}
