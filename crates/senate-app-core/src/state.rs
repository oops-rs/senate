//! What the app renders: a full, flat snapshot of the [`Model`], with every
//! sentence already written in the app's language ([`crate::text`]) and every
//! id written as a bracketed mention (`[senator::claude]`), the form
//! [`crate::ffi::split_mentions`] splits for display.
//!
//! Enum-valued fields come twice where the UI needs both: the wire spelling
//! to decide on (`suspended`) and a label to show (`state_label`).

use std::collections::HashSet;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use senate_core::conference::Stance;
use senate_core::{
    Address, Awaiting, CommissionBucket, ConferenceActionItem, ConferenceReport, ConferenceState,
    ConferenceSummary, DocketItem, Kind, Locale, Mention, SeatStatus, SenatorName, SpeakerSeat,
    ThreadSummary,
};
use senate_machine::approvals::Approval;
use senate_machine::ipc::{SenateDocket, SessionRow, StatusReply, StreamState};
use senate_machine::session::Runtime;
use serde::Serialize;

use crate::model::{CommissionEntry, Model, Waiting, escalated_to_now, presider_of};
use crate::text;

/// The app's whole picture of the daemon.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AppState {
    /// A `watch` stream is open.
    pub online: bool,
    /// Why the daemon is unreachable, when it is.
    pub offline_reason: Option<String>,
    /// The person this machine authenticates as: `alice`.
    pub person: Option<String>,
    /// Every Senate the daemon serves, the primary first.
    pub senates: Vec<SenateInfo>,
    /// The person's agents, in every Senate the daemon serves.
    pub agents: Vec<AgentInfo>,
    /// The menu-bar extra's text.
    pub menu: MenuState,
    /// Threads waiting on the person, merged across agents, longest waiting
    /// first.
    pub inbox: Vec<InboxThread>,
    /// Sponsored tasks across committees ("My Commissions" / 「委派追踪」),
    /// sorted by `Blocked → PendingAcceptance → CompletedUnread → InProgress`.
    pub commissions: Vec<CommissionThread>,
    /// Canonical prioritized, deduplicated unified Inbox feed combining
    /// Prompts, Approvals, Speaker Desk/Docket, Waiting Threads, and Commissions.
    pub inbox_feed: InboxFeed,
    /// Pending Codex approvals, oldest first.
    pub approvals: Vec<ApprovalRequest>,
    pub codex: Vec<CodexThreadInfo>,
    /// What awaits the Speaker of each Senate one of the person's agents
    /// presides over; empty when none does. Read-only: the presiding agent
    /// routes and covers, not the person.
    pub docket: Vec<DocketSenate>,
    /// This machine's hosted sessions, running first.
    pub sessions: Vec<HostedSession>,
    /// The sidebar's tree: each committee with this machine's sessions on
    /// it (hosted or started by the person), the sessions of no committee
    /// last.
    pub groups: Vec<crate::tree::SessionGroup>,
    pub counts: Counts,
    /// Explicit opt-in receiver bypass for cross-committee execution authorization.
    pub unsafe_ignore_execution_auth: bool,
    /// Cross-committee multi-party conferences visible to the user.
    pub conferences: Vec<ConferenceSummaryView>,
    /// The last failed action or read.
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ConferenceSeatView {
    pub target: String,
    pub committee: Option<String>,
    pub status: String,
    pub status_label: String,
    pub participant: Option<String>,
    pub delegated_by: Option<String>,
    pub ephemeral: bool,
    /// The latest recorded stance, or "overdue" for a missed sign-off.
    #[uniffi(default = None)]
    pub signoff_status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ConferenceActionItemView {
    pub description: String,
    pub owner: Option<String>,
    pub committee: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ConferenceReportView {
    pub summary: String,
    pub decisions: Vec<String>,
    pub action_items: Vec<ConferenceActionItemView>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ConferenceSummaryView {
    pub id: String,
    pub topic: String,
    pub convener: String,
    pub state: String,
    pub state_label: String,
    pub seats: Vec<ConferenceSeatView>,
    pub linked_threads_count: u32,
    pub round: u64,
    pub agent_hops_remaining: u8,
    pub created_at: SystemTime,
    pub adjourned_at: Option<SystemTime>,
    pub report: Option<ConferenceReportView>,
}

pub(crate) fn conference_summary_view(
    conf: &ConferenceSummary,
    locale: Locale,
) -> ConferenceSummaryView {
    let (state, state_label) = match conf.state {
        ConferenceState::Convening => (
            "convening".to_owned(),
            match locale {
                Locale::Zh => "召集中",
                Locale::En => "Convening",
            }
            .to_owned(),
        ),
        ConferenceState::InSession => (
            "in_session".to_owned(),
            match locale {
                Locale::Zh => "开会中",
                Locale::En => "In Session",
            }
            .to_owned(),
        ),
        ConferenceState::Adjourned => (
            "adjourned".to_owned(),
            match locale {
                Locale::Zh => "已散会",
                Locale::En => "Adjourned",
            }
            .to_owned(),
        ),
    };
    let seats = conf
        .seats
        .iter()
        .map(|s| {
            let (status, label, participant, delegated_by, ephemeral) = match &s.status {
                SeatStatus::Pending => (
                    "pending",
                    locale.pick("待入席", "Pending"),
                    None,
                    None,
                    false,
                ),
                SeatStatus::Absent => ("absent", locale.pick("缺席", "Absent"), None, None, false),
                SeatStatus::Seated {
                    participant,
                    delegated_by,
                    ephemeral,
                } => {
                    let (status, label) = match (delegated_by.is_some(), *ephemeral) {
                        (false, _) => ("seated", locale.pick("已入席", "Seated")),
                        (true, false) => ("delegate", locale.pick("代表", "Delegate")),
                        (true, true) => ("delegate", locale.pick("临时代表", "Ephemeral Delegate")),
                    };
                    (
                        status,
                        label,
                        Some(participant.in_text()),
                        delegated_by.as_ref().map(Address::in_text),
                        *ephemeral,
                    )
                }
            };
            let row = conf.signoffs.iter().find(|row| row.target == s.target);
            let current = row
                .and_then(|row| row.current.as_ref())
                .or_else(|| s.signoffs.last());
            let signoff_status = match current.map(|signoff| signoff.stance) {
                Some(Stance::Approve) => Some("approve"),
                Some(Stance::Concern) => Some("concern"),
                Some(Stance::Abstain) => Some("abstain"),
                None if row.is_some_and(|row| row.overdue) => Some("overdue"),
                None => None,
            }
            .map(str::to_owned);
            ConferenceSeatView {
                target: s.target.to_string(),
                committee: s.committee.as_ref().map(ToString::to_string),
                status: status.to_owned(),
                status_label: label.to_owned(),
                participant,
                delegated_by,
                ephemeral,
                signoff_status,
            }
        })
        .collect();
    let report = conf.report.as_ref().map(conference_report_view);
    ConferenceSummaryView {
        id: conf.id.to_string(),
        topic: conf.topic.clone(),
        convener: conf.convener.in_text(),
        state,
        state_label,
        seats,
        linked_threads_count: count(conf.linked_threads.len()),
        round: conf.floor.round,
        agent_hops_remaining: conf.floor.agent_hops_remaining,
        created_at: conf.created_at.into(),
        adjourned_at: conf.adjourned_at.map(Into::into),
        report,
    }
}

fn conference_report_view(report: &ConferenceReport) -> ConferenceReportView {
    ConferenceReportView {
        summary: report.summary.clone(),
        decisions: report.decisions.clone(),
        action_items: report
            .action_items
            .iter()
            .map(conference_action_item_view)
            .collect(),
    }
}

fn conference_action_item_view(item: &ConferenceActionItem) -> ConferenceActionItemView {
    ConferenceActionItemView {
        description: item.description.clone(),
        owner: item.owner.as_ref().map(Address::in_text),
        committee: item.committee.as_ref().map(ToString::to_string),
    }
}

/// One hosted session: a terminal this machine runs for a senator.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct HostedSession {
    #[uniffi(default = None)]
    pub attention_tier: Option<crate::AttentionTier>,
    #[uniffi(default = None)]
    pub attention_since: Option<i64>,
    pub display_name: String,
    pub active: bool,
    /// What commands take to name it: `committee::alias`, else its id.
    pub label: String,
    pub session_id: String,
    /// The senator it speaks as, as a mention.
    pub mention: String,
    pub committee: Option<String>,
    /// `claude`, `codex`.
    pub runtime: String,
    /// `opus · high`, when not the runtime's default.
    pub model: Option<String>,
    pub dir: String,
    pub running: bool,
    pub started_at: Option<SystemTime>,
    /// Someone is attached to its terminal now.
    pub attached: bool,
    /// Seconds since a person last typed into it.
    pub typed_secs_ago: Option<u64>,
    /// A permission prompt waits in it: what it asks about.
    pub prompt_tool: Option<String>,
    /// Since when a prompt waits.
    pub prompt_since: Option<SystemTime>,
    /// The prompt is one Senate can answer from here (`approve_session`):
    /// a Codex or Claude Code permission prompt, not a choice only seen on
    /// the screen.
    pub prompt_answerable: bool,
    /// Recorded paused (`senate session pause`): resume brings it back
    /// where it was.
    pub paused: bool,
    pub host_warning: Option<String>,
}

impl From<&SessionRow> for HostedSession {
    fn from(r: &SessionRow) -> Self {
        Self {
            attention_tier: Some(r.attention_tier),
            attention_since: r.attention_since,
            label: r.label(),
            display_name: r.display_name(false),
            active: r.is_active(),
            session_id: r.session_id.clone(),
            mention: Address::senator(&r.primary).in_text(),
            committee: r.committee.as_ref().map(ToString::to_string),
            runtime: r.runtime.as_str().to_string(),
            model: text::model_label(&r.model),
            dir: r.dir.display().to_string(),
            running: r.is_running(),
            started_at: r.started_at.map(Into::into),
            attached: r.attached,
            typed_secs_ago: r.typed_secs_ago,
            prompt_tool: r.prompt.as_ref().and_then(|p| p.tool.clone()),
            prompt_since: r.prompt.as_ref().map(|p| p.since.into()),
            prompt_answerable: r.prompt.as_ref().is_some_and(|p| !p.screen)
                && matches!(r.runtime, Runtime::Claude | Runtime::Codex),
            paused: r.paused,
            host_warning: r
                .host_health
                .as_deref()
                .map(senate_machine::ipc::HostHealth::notice),
        }
    }
}

/// The menu-bar extra: the lines of its menu and the badge.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MenuState {
    /// `Senate: online as alice` / `Senate: offline`.
    pub title: String,
    /// The longer form, with the offline reason.
    pub tooltip: String,
    /// `2 pending threads, 1 approval`.
    pub pending: String,
    /// One line per stream: `claude · refund-v2 · live · seq 120`.
    pub lines: Vec<String>,
    /// `Docket: 3 awaiting the Speaker`, only while an agent presides.
    pub docket: Option<String>,
    /// `1 terminal waiting for your permission`, only while one waits.
    pub prompts: Option<String>,
    /// Shown next to the icon when something waits on the person.
    pub badge: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct Counts {
    pub threads: u32,
    pub approvals: u32,
    pub codex: u32,
    /// Items awaiting a Speaker the person's agent holds.
    pub docket: u32,
    /// Hosted terminals with a permission prompt waiting for a person.
    pub prompts: u32,
    /// The threads of `threads` that wait on the person rather than on
    /// their agents.
    pub for_person: u32,
    /// What waits on the person: the threads for them, approvals, terminal
    /// prompts and what awaits a Speaker their agent holds. The number
    /// beside the menu bar icon.
    pub pending: u32,
}

/// One Senate the daemon serves, and who the person is in it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SenateInfo {
    /// The Senate's path (`acme/north-desk`), empty until the daemon knows
    /// it. Unique.
    pub key: String,
    /// `Senate` / `Senate acme/north-desk`.
    pub title: String,
    /// The Senate's path, when known.
    pub senate: Option<String>,
    /// The Senate where the person's agents sit directly: the one whose
    /// inboxes the app can read and answer in.
    pub primary: bool,
    pub server_url: String,
    /// The person, as a senior senator there: `[senator::alice]`.
    pub me: String,
    /// Who holds the Speaker's seat: `[speaker]` for the built-in Speaker,
    /// else the senator's mention (a person by their handle, the same in
    /// every Senate of the tree).
    pub speaker: Option<String>,
    /// The Speaker is the signed-in person.
    pub speaker_is_you: bool,
    /// The person's agent holding the seat, when it is one of theirs.
    pub presiding_agent: Option<String>,
    pub committees: Vec<CommitteeLine>,
    /// All committees and their chairs in this Senate.
    pub roster: Vec<RosterCommittee>,
    /// Each committee's chair, as this Senate's roles say.
    pub chairs: Vec<ChairLine>,
    /// The Senates registered below this one.
    pub children: Vec<ChildLine>,
    /// This Senate's registration with the Senate above, when it has one:
    /// `registered as carol-desk with https://…`.
    pub uplink: Option<String>,
}

/// One committee's chair.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RosterCommittee {
    pub committee: String,
    pub chair_id: Option<String>,
    pub chair_display_name: Option<String>,
    pub chair_live: bool,
    pub active_members: u32,
    pub pending: u32,
    /// Every recorded member, with the same active flag as the CLI.
    pub members: Vec<RosterMember>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RosterMember {
    pub senator_id: String,
    pub display_name: String,
    pub active: bool,
    pub runtime: Option<String>,
    pub session_state: Option<String>,
    pub status_title: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ChairLine {
    pub committee: String,
    /// The chair as a mention; `None`: the committee has none.
    pub chair: Option<String>,
}

/// A Senate registered below this one, and the seats it declares.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ChildLine {
    pub name: String,
    /// Its Speaker, as a mention.
    pub speaker: String,
    /// It declared its seats recently.
    pub online: bool,
    pub last_seen: Option<SystemTime>,
    pub seats: Vec<ChildSeatLine>,
}

/// A seat a child Senate declares: who, where, with what duty.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ChildSeatLine {
    pub committee: String,
    /// As people are shown it: `refund-dev（carol-desk）`.
    pub name: String,
    /// Its id in the child.
    pub senator: String,
    pub duty: Option<String>,
    /// `online`, `disconnected`, `absent`, ….
    pub presence: String,
    /// The presence in words, in the app's language.
    pub presence_label: String,
}

/// One agent's stream on one committee.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CommitteeLine {
    /// The agent's path: `claude`.
    pub agent: String,
    pub committee: String,
    /// `live`, `connecting`, `behind, retry in 12s (attempt 3)`, `stopped`.
    pub stream: String,
    pub live: bool,
    /// The agent's duty on the committee, when it has one.
    pub duty: Option<String>,
    /// The seq delivered so far.
    pub delivered: u64,
    pub sessions: u32,
}

/// One of the person's agents in one Senate.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AgentInfo {
    pub display_name: String,
    pub active: bool,
    /// `claude`: what an inbox filter compares.
    pub path: String,
    /// `[senator::claude]`.
    pub mention: String,
    /// The [`SenateInfo::key`] of the Senate it sits in.
    pub senate: String,
    /// `claude` or `codex`, from its sessions, when it has any.
    pub runtime: Option<String>,
    /// Sessions of it that are not ended.
    pub sessions: u32,
    /// Threads waiting on the person that are for this agent or escalated.
    /// Counted only where the app can read the inbox.
    pub pending: u32,
    /// It holds the Speaker's seat of a Senate here.
    pub presiding: bool,
    /// The app can read its inbox (it sits in the primary Senate).
    pub inbox: bool,
}

/// Structured delivery artifact exposed over UniFFI.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ArtifactItem {
    pub label: String,
    pub value: String,
}

/// Read-only downstream status mirror projected from an origin thread.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LinkedDownstreamView {
    pub committee: String,
    pub root: u64,
    pub state: String,
    pub state_label: String,
    pub phase: Option<String>,
    pub steps_done: u32,
    pub steps_total: u32,
    pub escalated_to: Option<String>,
    pub artifacts: Vec<ArtifactItem>,
    pub next_owner: Option<String>,
    pub awaiting_acceptance: bool,
}

/// A task sponsored by the person (`My Commissions` / 「委派追踪」).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CommissionThread {
    pub committee: String,
    pub root: u64,
    pub updated: u64,
    pub title: String,
    /// `"blocked"`, `"pending_acceptance"`, `"completed_unread"`, or `"in_progress"`.
    pub bucket: String,
    pub bucket_label: String,
    pub state: String,
    pub state_label: String,
    pub owner: Option<String>,
    pub summary_line: Option<String>,
    pub unread: bool,
    pub since: SystemTime,
    pub origin_label: Option<String>,
    pub phase: Option<String>,
    pub artifacts: Vec<ArtifactItem>,
    pub next_owner: Option<String>,
    pub awaiting_acceptance: bool,
    pub linked_downstream: Option<LinkedDownstreamView>,
}

/// An open thread waiting on the person. Addresses are bracketed mentions;
/// enum-valued fields carry the wire spelling and a label.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct InboxThread {
    pub committee: String,
    /// The thread's root seq: what reply, take and close name.
    pub root: u64,
    /// The thread's last seq: what `mark_read` takes to clear its news.
    pub updated: u64,
    pub title: String,
    pub kind: String,
    pub kind_label: String,
    /// `suspended` or `processing`: an answered (`active`) thread is not
    /// listed.
    pub state: String,
    pub state_label: String,
    /// Who wrote it: `[senator::copilot]`, or `[speaker::claude]`
    /// for the Speaker speaking for a senator.
    pub from: String,
    /// Whom a sender other than the Speaker spoke for.
    pub on_behalf_of: Option<String>,
    pub to: Vec<String>,
    /// When it entered its state.
    pub since: SystemTime,
    /// The agent session in charge: `[senator::claude]`.
    pub owner: Option<String>,
    pub triage: Option<String>,
    pub triage_label: Option<String>,
    pub reason: Option<String>,
    pub escalated_to: Option<String>,
    pub takeover: Option<String>,
    pub answered: bool,
    /// It waits on the person, not on their agents: escalated or addressed
    /// to them, something said to them they have not read, or parked on
    /// them. Threads without it are their agents' work in progress.
    pub for_person: bool,
    /// Who asks the person, as a mention: who escalated it to them, else
    /// who said what they have not read, else who opened the thread.
    pub asker: String,
    /// The person's agents (paths) it was addressed to.
    pub for_agents: Vec<String>,
    /// It was put to the person: it waits on them whichever agent it was for.
    pub escalated: bool,
    /// It asks the person for a yes or a no rather than a reply: escalated
    /// to them, or a request or a decision waiting on them. Listed on the
    /// Speaker's desk, among the approvals, not in the inbox.
    pub to_decide: bool,
    /// Something was said to the person in it that they have not seen:
    /// `news_*` describe the latest such event. It may be listed for this
    /// alone, with `state` `active` (answered).
    pub unread: bool,
    /// Who wrote it: `[senator::claude]`.
    pub news_from: Option<String>,
    /// Its kind (`answer`, `note`, `status` for an escalation) and a label.
    pub news_kind: Option<String>,
    pub news_kind_label: Option<String>,
    /// Its first line (an escalation's reason).
    pub news_line: Option<String>,
    pub phase: Option<String>,
    pub artifacts: Vec<ArtifactItem>,
    pub next_owner: Option<String>,
    pub awaiting_acceptance: bool,
    pub linked_downstream: Option<LinkedDownstreamView>,
}

/// A Codex app-server approval request the daemon relays.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ApprovalRequest {
    pub id: String,
    /// The Codex thread asking.
    pub thread: String,
    /// `command`, `file_change`, …
    pub kind: String,
    pub summary: String,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub reason: Option<String>,
    pub files: Vec<String>,
    pub received_at: SystemTime,
}

/// A Codex thread registered with the daemon.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CodexThreadInfo {
    pub thread: String,
    /// The agent it speaks as: `codex`.
    pub agent: String,
    pub committee: Option<String>,
    /// `live`, `stale`.
    pub state: String,
    pub state_label: String,
    pub cwd: String,
    pub branch: Option<String>,
    pub last_seen: SystemTime,
    /// Its pending approvals.
    pub approvals: u32,
}

/// What awaits the Speaker of one Senate.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DocketSenate {
    /// The [`SenateInfo::key`] of the Senate.
    pub senate: String,
    pub title: String,
    /// Who holds the seat, as a mention.
    pub speaker: Option<String>,
    /// Committees with something awaiting, each with the agents seated.
    pub committees: Vec<DocketCommittee>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DocketCommittee {
    pub committee: String,
    pub items: Vec<DocketEntry>,
    pub seats: Vec<SeatLine>,
}

/// Top-level category of a unified Inbox item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum InboxCategory {
    Approvals,
    Threads,
    Commissions,
}

/// Filter pills for the unified Inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum InboxFilter {
    All,
    Approvals,
    Threads,
    Commissions,
}

/// Typed payload for an item in [`InboxFeed`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum InboxItemPayload {
    Prompt {
        session: HostedSession,
    },
    Approval {
        approval: ApprovalRequest,
    },
    DeskThread {
        thread: InboxThread,
    },
    Docket {
        senate_title: String,
        entry: DocketEntry,
    },
    WaitingThread {
        thread: InboxThread,
    },
    Commission {
        commission: CommissionThread,
    },
}

/// One item in the canonical unified Inbox feed.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct InboxItem {
    /// Stable unique identifier (`prompt:...`, `approval:...`, `desk:...`,
    /// `docket:...`, `thread:...`, `commission:...`).
    pub id: String,
    pub category: InboxCategory,
    /// True when the underlying thread also appears in Waiting / Speaker Desk
    /// (always `false` in `InboxFeed.items`, may be `true` in `InboxFeed.commissions`).
    pub in_waiting: bool,
    pub payload: InboxItemPayload,
}

/// Invariant badge/pill counts for the unified Inbox across filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, uniffi::Record)]
pub struct InboxCounts {
    /// Total items in the deduplicated `All` view
    /// (`approvals + threads + deduplicated_commissions`).
    pub all: u32,
    /// Total items in `Approvals` (prompts + Codex approvals + desk threads + docket items).
    pub approvals: u32,
    /// Total items in `Threads` (waiting threads for the person, excluding desk threads).
    pub threads: u32,
    /// Total items in `Commissions` (all active/unread commissions, before `All` deduplication).
    pub commissions: u32,
    /// Commissions kept in the `All` view after deduplicating threads in Waiting/Desk.
    pub deduplicated_commissions: u32,
    /// Sidebar/app badge count: `approvals + threads + deduplicated actionable commissions`
    /// (excluding `in_progress`).
    pub actionable_badge: u32,
    /// Background agent threads (`!for_person`), excluded from `all` and `threads`.
    pub working: u32,
}

/// Canonical prioritized, deduplicated unified Inbox projection.
#[derive(Debug, Clone, PartialEq, Eq, Default, uniffi::Record)]
pub struct InboxFeed {
    /// Prioritized, deduplicated items for `All`:
    /// Prompts -> Codex Approvals -> Desk Threads -> Speaker Docket -> Waiting Threads -> Deduplicated Commissions.
    pub items: Vec<InboxItem>,
    /// All commissions (including those also in Waiting/Desk) for the `Commissions` filter.
    pub commissions: Vec<InboxItem>,
    /// Background agent work (`!for_person`).
    pub working: Vec<InboxThread>,
    /// Invariant counts across all filters.
    pub counts: InboxCounts,
}

impl InboxFeed {
    /// Items to render for `filter`.
    pub fn filtered(&self, filter: InboxFilter) -> Vec<InboxItem> {
        match filter {
            InboxFilter::All => self.items.clone(),
            InboxFilter::Approvals => self
                .items
                .iter()
                .filter(|item| item.category == InboxCategory::Approvals)
                .cloned()
                .collect(),
            InboxFilter::Threads => self
                .items
                .iter()
                .filter(|item| item.category == InboxCategory::Threads)
                .cloned()
                .collect(),
            InboxFilter::Commissions => self.commissions.clone(),
        }
    }
}

/// Build the canonical prioritized, deduplicated [`InboxFeed`].
pub fn build_inbox_feed(
    sessions: &[HostedSession],
    approvals: &[ApprovalRequest],
    inbox: &[InboxThread],
    docket: &[DocketSenate],
    commissions: &[CommissionThread],
    agent_filter: Option<&str>,
    query: Option<&str>,
) -> InboxFeed {
    let agent = agent_filter.map(str::trim).filter(|s| !s.is_empty());
    let q = query.map(str::trim).unwrap_or("");
    let q_lower = (!q.is_empty()).then(|| q.to_lowercase());

    let contains = |haystack: &str| -> bool {
        q_lower
            .as_ref()
            .is_none_or(|ql| haystack.to_lowercase().contains(ql))
    };

    let mut prompts: Vec<&HostedSession> = sessions
        .iter()
        .filter(|s| {
            s.prompt_since.is_some()
                && [
                    s.display_name.as_str(),
                    s.mention.as_str(),
                    s.committee.as_deref().unwrap_or(""),
                    s.prompt_tool.as_deref().unwrap_or(""),
                    s.runtime.as_str(),
                ]
                .into_iter()
                .any(contains)
        })
        .collect();
    prompts.sort_by(|a, b| {
        a.prompt_since
            .unwrap_or(SystemTime::UNIX_EPOCH)
            .cmp(&b.prompt_since.unwrap_or(SystemTime::UNIX_EPOCH))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });

    let mut sorted_approvals: Vec<&ApprovalRequest> = approvals
        .iter()
        .filter(|a| {
            [
                a.summary.as_str(),
                a.command.as_deref().unwrap_or(""),
                a.cwd.as_deref().unwrap_or(""),
                a.reason.as_deref().unwrap_or(""),
                a.thread.as_str(),
            ]
            .into_iter()
            .any(contains)
        })
        .collect();
    sorted_approvals.sort_by(|a, b| {
        a.received_at
            .cmp(&b.received_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    let matches_agent = |t: &InboxThread| -> bool {
        agent.is_none_or(|af| t.for_agents.iter().any(|a| a == af) || t.escalated)
    };
    let matches_thread_query = |t: &InboxThread| -> bool {
        if q_lower.is_none() {
            return true;
        }
        let root_str = t.root.to_string();
        [
            t.title.as_str(),
            t.committee.as_str(),
            t.from.as_str(),
            t.news_line.as_deref().unwrap_or(""),
            root_str.as_str(),
        ]
        .into_iter()
        .any(contains)
    };

    let mut desk_threads: Vec<&InboxThread> = inbox
        .iter()
        .filter(|t| t.for_person && t.to_decide && matches_agent(t) && matches_thread_query(t))
        .collect();
    desk_threads.sort_by(|a, b| {
        a.since
            .cmp(&b.since)
            .then_with(|| a.committee.cmp(&b.committee))
            .then_with(|| a.root.cmp(&b.root))
    });

    let mut docket_items: Vec<(&str, &DocketEntry)> = docket
        .iter()
        .flat_map(|senate| {
            senate.committees.iter().flat_map(move |committee| {
                committee
                    .items
                    .iter()
                    .map(move |entry| (senate.title.as_str(), entry))
            })
        })
        .filter(|(_, d)| {
            if q_lower.is_none() {
                return true;
            }
            let seq_str = d.seq.to_string();
            [
                d.body.as_str(),
                d.why.as_str(),
                d.committee.as_str(),
                d.by.as_str(),
                seq_str.as_str(),
            ]
            .into_iter()
            .any(contains)
        })
        .collect();
    docket_items.sort_by(|(_, a), (_, b)| {
        a.since
            .cmp(&b.since)
            .then_with(|| a.committee.cmp(&b.committee))
            .then_with(|| a.seq.cmp(&b.seq))
    });

    let mut waiting_threads: Vec<&InboxThread> = inbox
        .iter()
        .filter(|t| t.for_person && !t.to_decide && matches_agent(t) && matches_thread_query(t))
        .collect();
    waiting_threads.sort_by(|a, b| {
        a.since
            .cmp(&b.since)
            .then_with(|| a.committee.cmp(&b.committee))
            .then_with(|| a.root.cmp(&b.root))
    });

    let mut working: Vec<InboxThread> = inbox
        .iter()
        .filter(|t| !t.for_person && matches_agent(t) && matches_thread_query(t))
        .cloned()
        .collect();
    working.sort_by(|a, b| {
        a.since
            .cmp(&b.since)
            .then_with(|| a.committee.cmp(&b.committee))
            .then_with(|| a.root.cmp(&b.root))
    });

    let waiting_keys: HashSet<(&str, u64)> = desk_threads
        .iter()
        .chain(waiting_threads.iter())
        .map(|t| (t.committee.as_str(), t.root))
        .collect();

    let mut filtered_commissions: Vec<&CommissionThread> = commissions
        .iter()
        .filter(|c| {
            let Some(ql) = &q_lower else {
                return true;
            };
            c.title.to_lowercase().contains(ql)
                || c.committee.to_lowercase().contains(ql)
                || c.phase
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(ql))
                || c.next_owner
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(ql))
                || c.summary_line
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(ql))
                || c.origin_label
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(ql))
                || c.owner
                    .as_deref()
                    .is_some_and(|v| v.to_lowercase().contains(ql))
                || c.artifacts.iter().any(|a| {
                    a.label.to_lowercase().contains(ql) || a.value.to_lowercase().contains(ql)
                })
                || c.root.to_string() == q
        })
        .collect();
    filtered_commissions.sort_by_key(|c| {
        (
            commission_bucket_rank(&c.bucket),
            std::cmp::Reverse(c.updated),
            c.committee.clone(),
            c.root,
        )
    });

    let mut items = Vec::with_capacity(
        prompts.len()
            + sorted_approvals.len()
            + desk_threads.len()
            + docket_items.len()
            + waiting_threads.len()
            + filtered_commissions.len(),
    );

    for session in &prompts {
        items.push(InboxItem {
            id: format!("prompt:{}", session.session_id),
            category: InboxCategory::Approvals,
            in_waiting: false,
            payload: InboxItemPayload::Prompt {
                session: (*session).clone(),
            },
        });
    }
    for approval in &sorted_approvals {
        items.push(InboxItem {
            id: format!("approval:{}", approval.id),
            category: InboxCategory::Approvals,
            in_waiting: false,
            payload: InboxItemPayload::Approval {
                approval: (*approval).clone(),
            },
        });
    }
    for thread in &desk_threads {
        items.push(InboxItem {
            id: format!("desk:{}:{}", thread.committee, thread.root),
            category: InboxCategory::Approvals,
            in_waiting: false,
            payload: InboxItemPayload::DeskThread {
                thread: (*thread).clone(),
            },
        });
    }
    for (senate_title, entry) in &docket_items {
        items.push(InboxItem {
            id: format!("docket:{}:{}", entry.committee, entry.seq),
            category: InboxCategory::Approvals,
            in_waiting: false,
            payload: InboxItemPayload::Docket {
                senate_title: (*senate_title).to_string(),
                entry: (*entry).clone(),
            },
        });
    }
    for thread in &waiting_threads {
        items.push(InboxItem {
            id: format!("thread:{}:{}", thread.committee, thread.root),
            category: InboxCategory::Threads,
            in_waiting: false,
            payload: InboxItemPayload::WaitingThread {
                thread: (*thread).clone(),
            },
        });
    }

    let mut all_commissions = Vec::with_capacity(filtered_commissions.len());
    let mut deduplicated_commissions_count = 0usize;
    let mut deduplicated_actionable_count = 0usize;

    for commission in filtered_commissions {
        let in_waiting = waiting_keys.contains(&(commission.committee.as_str(), commission.root));
        let item = InboxItem {
            id: format!("commission:{}:{}", commission.committee, commission.root),
            category: InboxCategory::Commissions,
            in_waiting,
            payload: InboxItemPayload::Commission {
                commission: commission.clone(),
            },
        };
        if !in_waiting {
            deduplicated_commissions_count += 1;
            if commission.bucket != "in_progress" {
                deduplicated_actionable_count += 1;
            }
            items.push(InboxItem {
                id: item.id.clone(),
                category: InboxCategory::Commissions,
                in_waiting: false,
                payload: item.payload.clone(),
            });
        }
        all_commissions.push(item);
    }

    let approvals_count =
        prompts.len() + sorted_approvals.len() + desk_threads.len() + docket_items.len();
    let threads_count = waiting_threads.len();
    let all_count = approvals_count + threads_count + deduplicated_commissions_count;
    let actionable_badge = approvals_count + threads_count + deduplicated_actionable_count;

    InboxFeed {
        items,
        counts: InboxCounts {
            all: count(all_count),
            approvals: count(approvals_count),
            threads: count(threads_count),
            commissions: count(all_commissions.len()),
            deduplicated_commissions: count(deduplicated_commissions_count),
            actionable_badge: count(actionable_badge),
            working: count(working.len()),
        },
        commissions: all_commissions,
        working,
    }
}

fn commission_bucket_rank(bucket: &str) -> u8 {
    match bucket {
        "blocked" => 0,
        "pending_acceptance" => 1,
        "completed_unread" => 2,
        "in_progress" => 3,
        _ => 4,
    }
}

/// One item awaiting the Speaker.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DocketEntry {
    pub committee: String,
    pub seq: u64,
    pub kind_label: String,
    /// The author as shown to people, with the takeover or companion word.
    pub by: String,
    /// The event's text; may hold bracketed mentions.
    pub body: String,
    /// `pick`, `addressed` or `away`.
    pub awaiting: String,
    /// Why it waits, in words; holds bracketed mentions.
    pub why: String,
    /// The agents to choose from or that are away, as mentions.
    pub agents: Vec<String>,
    pub since: SystemTime,
}

/// One agent seated in a Senate, as the Speaker sees it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SeatLine {
    pub agent: String,
    pub connected: bool,
    /// The summary line of its latest checkpoint.
    pub checkpoint: Option<String>,
    pub open_threads: u32,
}

impl AppState {
    pub fn from_model(model: &Model, now: DateTime<Utc>) -> Self {
        let locale = model.locale;
        let status = model.status.as_ref().filter(|_| model.online);
        // Offline, nothing is claimed to wait: what the model still holds
        // is the last picture, not the present.
        let waiting = if model.online {
            model.waiting()
        } else {
            Vec::new()
        };
        let approvals: Vec<&Approval> = {
            let mut a: Vec<&Approval> = model.approvals.values().collect();
            a.sort_by_key(|a| a.received_at);
            a
        };
        let codex = if model.online {
            codex_threads(model, &approvals)
        } else {
            Vec::new()
        };
        let docket = docket(model);
        let docket_items = if model.online {
            model.docket_items()
        } else {
            0
        };
        let senates: Vec<SenateInfo> = if model.online {
            model
                .senates()
                .enumerate()
                .map(|(i, s)| {
                    let mut info = senate_info(s, i == 0, locale, now);
                    if i == 0 {
                        info.roster = model.roster.iter().map(roster_committee).collect();
                    }
                    info
                })
                .collect()
        } else {
            Vec::new()
        };
        let agents = if model.online {
            agents(model, &waiting)
        } else {
            Vec::new()
        };
        let sessions: Vec<HostedSession> = if model.online {
            model
                .sessions
                .iter()
                .flat_map(|s| &s.rows)
                .map(HostedSession::from)
                .collect()
        } else {
            Vec::new()
        };
        let prompts = if model.online {
            model.waiting_prompts()
        } else {
            0
        };
        let for_person = waiting.iter().filter(|w| w.for_person).count();
        let counts = Counts {
            threads: count(waiting.len()),
            for_person: count(for_person),
            approvals: count(approvals.len()),
            codex: count(codex.len()),
            docket: count(docket_items),
            prompts: count(prompts),
            pending: count(for_person + approvals.len() + prompts + docket_items),
        };
        let offline_reason = model.offline.as_ref().map(|o| o.text(locale));
        let menu = menu(
            model,
            &senates,
            for_person,
            approvals.len(),
            docket_items,
            prompts,
            offline_reason.as_deref(),
        );
        let inbox: Vec<InboxThread> = waiting.iter().map(|w| inbox_thread(w, locale)).collect();
        let commissions: Vec<CommissionThread> = if model.online {
            model
                .commissions()
                .into_iter()
                .map(|c| commission_thread(&c, locale))
                .collect()
        } else {
            Vec::new()
        };
        let approval_requests: Vec<ApprovalRequest> =
            approvals.into_iter().map(Into::into).collect();
        let inbox_feed = if model.online {
            build_inbox_feed(
                &sessions,
                &approval_requests,
                &inbox,
                &docket,
                &commissions,
                None,
                None,
            )
        } else {
            InboxFeed::default()
        };
        Self {
            online: model.online,
            offline_reason,
            person: status.map(|s| s.person.to_string()),
            senates,
            agents,
            menu,
            inbox,
            commissions,
            inbox_feed,
            approvals: approval_requests,
            codex,
            docket,
            sessions,
            groups: if model.online {
                crate::tree::groups(model, &waiting)
            } else {
                Vec::new()
            },
            counts,
            unsafe_ignore_execution_auth: status.is_some_and(|s| s.unsafe_ignore_execution_auth),
            conferences: if model.online {
                model
                    .conferences
                    .iter()
                    .map(|c| conference_summary_view(c, locale))
                    .collect()
            } else {
                Vec::new()
            },
            last_error: model.last_error.as_ref().map(|f| f.text(locale)),
        }
    }
}

fn menu(
    model: &Model,
    senates: &[SenateInfo],
    threads: usize,
    approvals: usize,
    docket_items: usize,
    prompts: usize,
    offline: Option<&str>,
) -> MenuState {
    let locale = model.locale;
    if !model.online {
        return MenuState {
            title: text::offline_title(locale),
            tooltip: text::offline_tooltip(locale, offline),
            pending: text::offline_pending(locale),
            lines: Vec::new(),
            docket: None,
            prompts: None,
            badge: None,
        };
    }
    let person = model
        .status
        .as_ref()
        .map(|s| s.person.to_string())
        .unwrap_or_default();
    let pending = text::pending(locale, threads, approvals);
    let lines = senates
        .iter()
        .flat_map(|s| &s.committees)
        .map(|c| {
            format!(
                "{} · {} · {} · seq {}",
                c.agent, c.committee, c.stream, c.delivered
            )
        })
        .collect();
    let total = threads + approvals + prompts + docket_items;
    MenuState {
        title: text::online_title(locale, &person),
        tooltip: format!("Senate · {pending}"),
        pending,
        lines,
        docket: model
            .presiding()
            .then(|| text::docket_line(locale, docket_items)),
        prompts: (prompts > 0).then(|| text::prompts_line(locale, prompts)),
        badge: (total > 0).then(|| total.to_string()),
    }
}

fn senate_info(s: &StatusReply, primary: bool, locale: Locale, now: DateTime<Utc>) -> SenateInfo {
    let senate = s.senate.as_ref().map(ToString::to_string);
    SenateInfo {
        key: senate.clone().unwrap_or_default(),
        title: text::senate_title(locale, senate.as_deref()),
        senate,
        primary,
        server_url: s.server_url.clone(),
        me: Address::senior(&s.person).in_text(),
        speaker: speaker_mention(s),
        speaker_is_you: speaker_is_person(s),
        presiding_agent: presider_of(s).map(ToString::to_string),
        roster: Vec::new(),
        committees: s
            .committees
            .iter()
            .map(|c| CommitteeLine {
                agent: c.agent.to_string(),
                committee: c.committee.to_string(),
                stream: text::stream(locale, c.stream.as_ref(), now),
                live: matches!(c.stream, Some(StreamState::Connected { .. })),
                duty: c.duty.clone(),
                delivered: c.delivered.0,
                sessions: count(c.sessions),
            })
            .collect(),
        chairs: s
            .roles
            .iter()
            .flat_map(|r| &r.chairs)
            .map(|c| ChairLine {
                committee: c.committee.to_string(),
                chair: c.chair.as_ref().map(|p| Address::senator(p).in_text()),
            })
            .collect(),
        children: s
            .roles
            .iter()
            .flat_map(|r| &r.children)
            .map(|c| child_line(c, locale, now))
            .collect(),
        uplink: s
            .roles
            .as_ref()
            .and_then(|r| r.uplink.as_ref())
            .map(|u| text::uplink(locale, u)),
    }
}

fn roster_committee(c: &senate_machine::ipc::RosterCommittee) -> RosterCommittee {
    RosterCommittee {
        committee: c.committee.to_string(),
        chair_id: c.chair.as_ref().map(ToString::to_string),
        chair_display_name: c.chair_display_name.clone(),
        chair_live: c.chair_live,
        active_members: count(c.active_members()),
        pending: count(c.pending),
        members: c
            .members
            .iter()
            .map(|member| RosterMember {
                senator_id: member.senator.to_string(),
                display_name: member.display_name.clone(),
                active: member.active,
                runtime: member.runtime.map(|r| r.as_str().to_owned()),
                session_state: member.session_state.clone(),
                status_title: member.status_title.clone(),
                session_id: member.session_id.clone(),
            })
            .collect(),
    }
}

fn child_line(c: &senate_core::ChildSenate, locale: Locale, now: DateTime<Utc>) -> ChildLine {
    ChildLine {
        name: c.name.to_string(),
        speaker: Address::senator(&c.speaker).in_text(),
        online: c.is_online(now),
        last_seen: c.last_seen.map(Into::into),
        seats: c
            .seats
            .iter()
            .map(|seat| ChildSeatLine {
                committee: seat.committee.to_string(),
                name: crate::names::seat_name(
                    locale,
                    &seat.alias.as_ref().map_or_else(
                        || senate_core::alias::short_name(&seat.senator),
                        ToString::to_string,
                    ),
                    c.name.as_str(),
                ),
                senator: seat.senator.to_string(),
                duty: seat.duty.clone(),
                presence: seat.presence.as_str().to_string(),
                presence_label: text::presence(locale, seat.presence).to_string(),
            })
            .collect(),
    }
}

/// The Speaker as the Senate's office says: it names a Speaker who sits in
/// the Senate above (a child Senate's person Speaker), where `/v1/me`'s
/// seat names whoever works this Senate's desk. The seat only for an
/// older daemon, which gives no office.
pub(crate) fn speaker_mention(s: &StatusReply) -> Option<String> {
    match s.roles.as_ref().and_then(|r| r.office.as_ref()) {
        Some(office) if office.kind == senate_core::SenatorKind::Person => {
            Some(Address::senator(office.speaker.name()).in_text())
        }
        Some(office) => Some(office.speaker.in_text()),
        None => s.speaker.as_ref().map(seat_mention),
    }
}

/// Whether the Speaker is the person this daemon serves.
pub(crate) fn speaker_is_person(s: &StatusReply) -> bool {
    match s.roles.as_ref().and_then(|r| r.office.as_ref()) {
        Some(office) => {
            office.kind == senate_core::SenatorKind::Person
                && office.speaker.name().as_str() == s.person.as_str()
        }
        None => {
            matches!(&s.speaker, Some(SpeakerSeat::Senator(p)) if p.as_str() == s.person.as_str())
        }
    }
}

fn seat_mention(seat: &SpeakerSeat) -> String {
    match seat {
        SpeakerSeat::BuiltIn => Mention::Speaker.to_string(),
        SpeakerSeat::Senator(p) => Address::senator(p).in_text(),
    }
}

/// The person's agents: every agent a stream or a live session names, in
/// each Senate, the primary Senate's first.
fn agents(model: &Model, waiting: &[Waiting]) -> Vec<AgentInfo> {
    let presiding: Vec<&SenatorName> = model.senates().filter_map(presider_of).collect();
    let mut out = Vec::new();
    for (i, s) in model.senates().enumerate() {
        let senate = s
            .senate
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let names = crate::names::current();
        let mut paths: Vec<&SenatorName> = s.committees.iter().map(|c| &c.agent).collect();
        for x in s.sessions.iter() {
            paths.push(&x.agent);
        }
        paths.sort();
        paths.dedup();
        for path in paths {
            let sessions: Vec<_> = s
                .sessions
                .iter()
                .filter(|x| {
                    &x.agent == path && x.state != senate_machine::session::SessionState::Ended
                })
                .collect();
            let active = i == 0
                && model
                    .roster
                    .iter()
                    .flat_map(|c| &c.members)
                    .any(|m| &m.senator == path && m.active)
                || s.committees
                    .iter()
                    .any(|c| &c.agent == path && c.is_active())
                || sessions
                    .iter()
                    .any(|x| s.hosted.contains_key(&x.session_id));
            out.push(AgentInfo {
                display_name: names.display(
                    &Mention::Senator(path.clone()),
                    sessions
                        .iter()
                        .max_by_key(|s| s.last_seen)
                        .and_then(|s| s.committee()),
                ),
                active,
                path: path.to_string(),
                mention: Address::senator(path).in_text(),
                senate: senate.clone(),
                runtime: sessions.first().map(|x| x.runtime.as_str().to_string()),
                sessions: count(sessions.len()),
                pending: if i == 0 {
                    count(
                        waiting
                            .iter()
                            .filter(|w| w.escalated || w.for_agents.contains(path))
                            .count(),
                    )
                } else {
                    0
                },
                presiding: presiding.contains(&path),
                inbox: i == 0,
            });
        }
    }
    out
}

/// Who asks the person about the thread ([`InboxThread::asker`]).
fn asker(w: &Waiting) -> String {
    let t = &w.thread;
    let author = |from: &Address, on_behalf_of: Option<&Address>| {
        Mention::author(from, on_behalf_of).map_or_else(|| from.in_text(), |m| m.to_string())
    };
    if w.escalated
        && let Some(e) = &t.escalation
    {
        return author(&e.by, None);
    }
    if let Some(d) = &w.unread {
        return author(&d.from, d.on_behalf_of.as_ref());
    }
    author(&t.from, t.on_behalf_of.as_ref())
}

pub(crate) fn artifact_items(items: &[senate_core::ArtifactRef]) -> Vec<ArtifactItem> {
    items
        .iter()
        .map(|a| ArtifactItem {
            label: a.label.clone(),
            value: a.value.clone(),
        })
        .collect()
}

fn linked_downstream_view(
    linked: Option<&senate_core::LinkedTaskSummary>,
    locale: Locale,
) -> Option<LinkedDownstreamView> {
    linked.map(|d| LinkedDownstreamView {
        committee: d.committee.to_string(),
        root: d.root.0,
        state: wire(&d.state),
        state_label: match d.forwarded_request_state {
            Some(state) => format!("{} · {}", text::state(locale, d.state), state.label(locale)),
            None => text::state(locale, d.state).to_string(),
        },
        phase: d.phase.clone(),
        steps_done: d.steps_done,
        steps_total: d.steps_total,
        escalated_to: d
            .escalation
            .as_ref()
            .map(|e| Address::senior(&e.to).in_text()),
        artifacts: artifact_items(&d.artifacts),
        next_owner: d.next_owner.as_ref().map(Address::in_text),
        awaiting_acceptance: d.awaiting_acceptance,
    })
}

pub(crate) fn commission_thread(c: &CommissionEntry, locale: Locale) -> CommissionThread {
    let t = &c.thread;
    let bucket = match c.bucket {
        CommissionBucket::Blocked => "blocked",
        CommissionBucket::PendingAcceptance => "pending_acceptance",
        CommissionBucket::CompletedUnread => "completed_unread",
        CommissionBucket::InProgress => "in_progress",
        CommissionBucket::CompletedRead => "completed_read",
    };
    let bucket_label = match (c.bucket, locale) {
        (CommissionBucket::Blocked, Locale::Zh) => "阻塞中",
        (CommissionBucket::Blocked, Locale::En) => "Blocked",
        (CommissionBucket::PendingAcceptance, Locale::Zh) => "待验收",
        (CommissionBucket::PendingAcceptance, Locale::En) => "Pending acceptance",
        (CommissionBucket::CompletedUnread, Locale::Zh) => "已完成",
        (CommissionBucket::CompletedUnread, Locale::En) => "Completed",
        (CommissionBucket::InProgress, Locale::Zh) => "推进中",
        (CommissionBucket::InProgress, Locale::En) => "In progress",
        (CommissionBucket::CompletedRead, Locale::Zh) => "已完成",
        (CommissionBucket::CompletedRead, Locale::En) => "Completed",
    }
    .to_string();
    let origin_label = t.origin.as_ref().and_then(|o| {
        o.locator.committee().map(|oc| match locale {
            Locale::Zh => format!("来自 {oc} #{}", o.thread.0),
            Locale::En => format!("from {oc} #{}", o.thread.0),
        })
    });
    let summary_line = match c.bucket {
        CommissionBucket::Blocked => t
            .escalation
            .as_ref()
            .and_then(|e| e.reason.clone())
            .or_else(|| t.reason.clone()),
        CommissionBucket::CompletedUnread | CommissionBucket::CompletedRead => {
            t.answer_line.clone()
        }
        CommissionBucket::PendingAcceptance => t
            .answer_line
            .clone()
            .or_else(|| t.steps.last().map(|s| s.label.clone())),
        CommissionBucket::InProgress => t.steps.last().map(|s| s.label.clone()),
    };
    CommissionThread {
        committee: c.committee.to_string(),
        root: t.root.0,
        updated: t.updated.0,
        title: t.title.clone(),
        bucket: bucket.to_string(),
        bucket_label,
        state: wire(&t.state),
        state_label: text::state(locale, t.state).to_string(),
        owner: t
            .owner
            .as_ref()
            .map(|o| Address::senator(&o.agent).in_text()),
        summary_line,
        unread: c.bucket == CommissionBucket::CompletedUnread,
        since: t.since_ts.into(),
        origin_label,
        phase: t.phase.clone(),
        artifacts: artifact_items(&t.artifacts),
        next_owner: t.next_owner.as_ref().map(Address::in_text),
        awaiting_acceptance: t.awaiting_acceptance,
        linked_downstream: linked_downstream_view(t.linked_downstream.as_ref(), locale),
    }
}

pub(crate) fn inbox_thread(w: &Waiting, locale: Locale) -> InboxThread {
    let t: &ThreadSummary = &w.thread;
    let author = Mention::author(&t.from, t.on_behalf_of.as_ref());
    InboxThread {
        committee: w.committee.to_string(),
        root: t.root.0,
        updated: t.updated.0,
        title: t.title.clone(),
        kind: t.kind.as_str().to_string(),
        kind_label: text::kind(locale, &t.kind),
        state: wire(&t.state),
        state_label: text::state(locale, t.state).to_string(),
        from: author
            .as_ref()
            .map_or_else(|| t.from.in_text(), ToString::to_string),
        on_behalf_of: match author {
            Some(_) => None,
            None => t.on_behalf_of.as_ref().map(Address::in_text),
        },
        to: t.to.iter().map(Address::in_text).collect(),
        since: t.since_ts.into(),
        owner: t
            .owner
            .as_ref()
            .map(|o| Address::senator(&o.agent).in_text()),
        triage: t.triage.as_ref().map(wire),
        triage_label: t.triage.map(|v| text::triage(locale, v).to_string()),
        reason: t.reason.clone(),
        escalated_to: escalated_to_now(t).map(|n| Address::senior(n).in_text()),
        takeover: t.takeover.as_ref().map(|n| Address::senior(n).in_text()),
        answered: t.answered,
        for_person: w.for_person,
        asker: asker(w),
        for_agents: w.for_agents.iter().map(ToString::to_string).collect(),
        escalated: w.escalated,
        to_decide: w.for_person
            && (w.escalated || matches!(t.kind, Kind::Request | Kind::Decision)),
        unread: w.unread.is_some(),
        news_from: w.unread.as_ref().map(|d| {
            Mention::author(&d.from, d.on_behalf_of.as_ref())
                .map_or_else(|| d.from.in_text(), |m| m.to_string())
        }),
        news_kind: w.unread.as_ref().map(|d| {
            if d.escalated {
                "escalated".to_string()
            } else {
                d.kind.as_str().to_string()
            }
        }),
        news_kind_label: w.unread.as_ref().map(|d| {
            if d.escalated {
                text::escalated_word(locale).to_string()
            } else {
                text::kind(locale, &d.kind)
            }
        }),
        news_line: w.unread.as_ref().map(|d| d.line.clone()),
        phase: t.phase.clone(),
        artifacts: artifact_items(&t.artifacts),
        next_owner: t.next_owner.as_ref().map(Address::in_text),
        awaiting_acceptance: t.awaiting_acceptance,
        linked_downstream: linked_downstream_view(t.linked_downstream.as_ref(), locale),
    }
}

fn codex_threads(model: &Model, approvals: &[&Approval]) -> Vec<CodexThreadInfo> {
    model
        .codex_sessions()
        .into_iter()
        .map(|x| CodexThreadInfo {
            thread: x.session_id.clone(),
            agent: x.agent.to_string(),
            committee: x.committee().map(ToString::to_string),
            state: wire(&x.state),
            state_label: text::session_state(model.locale, x.is_live()).to_string(),
            cwd: x.cwd.display().to_string(),
            branch: x.branch.clone(),
            last_seen: x.last_seen.into(),
            approvals: count(
                approvals
                    .iter()
                    .filter(|a| a.session_id == x.session_id)
                    .count(),
            ),
        })
        .collect()
}

fn docket(model: &Model) -> Vec<DocketSenate> {
    let Some(reply) = model.docket.as_ref().filter(|_| model.online) else {
        return Vec::new();
    };
    reply
        .senates
        .iter()
        .map(|s| docket_senate(s, model.locale))
        .collect()
}

fn docket_senate(s: &SenateDocket, locale: Locale) -> DocketSenate {
    let senate = s.senate.as_ref().map(ToString::to_string);
    DocketSenate {
        senate: senate.clone().unwrap_or_default(),
        title: text::senate_title(locale, senate.as_deref()),
        speaker: s
            .pages
            .iter()
            .find_map(|p| p.speaker.as_ref())
            .map(seat_mention),
        committees: s
            .pages
            .iter()
            .filter(|p| !p.items.is_empty())
            .map(|p| DocketCommittee {
                committee: p.committee.to_string(),
                items: p.items.iter().map(|i| docket_entry(i, locale)).collect(),
                seats: p
                    .seats
                    .iter()
                    .map(|seat| SeatLine {
                        agent: Address::senator(&seat.agent).in_text(),
                        connected: seat.connected,
                        checkpoint: seat.checkpoint.as_ref().map(|c| c.summary.clone()),
                        open_threads: count(seat.open_threads),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn docket_entry(item: &DocketItem, locale: Locale) -> DocketEntry {
    let e = &item.event;
    let mentions = |paths: &[SenatorName]| -> Vec<String> {
        paths
            .iter()
            .map(|p| Address::senator(p).in_text())
            .collect()
    };
    let (awaiting, agents, why) = match &item.awaiting {
        Awaiting::Pick { candidates, .. } => {
            let agents = mentions(candidates);
            let why = text::awaiting_pick(locale, &agents);
            ("pick", agents, why)
        }
        Awaiting::Addressed => ("addressed", Vec::new(), text::awaiting_addressed(locale)),
        Awaiting::Away { agents } => {
            let agents = mentions(agents);
            let why = text::awaiting_away(locale, &agents);
            ("away", agents, why)
        }
        Awaiting::ChildOffline { child } => (
            "child_offline",
            Vec::new(),
            text::awaiting_child_offline(locale, child.as_str()),
        ),
    };
    DocketEntry {
        committee: e.committee.to_string(),
        seq: e.seq.0,
        kind_label: text::kind(locale, &e.kind),
        by: e.byline(locale).unwrap_or_else(|| e.from.in_text()),
        body: e.body.clone(),
        awaiting: awaiting.to_string(),
        why,
        agents,
        since: e.ts.into(),
    }
}

impl From<&Approval> for ApprovalRequest {
    fn from(a: &Approval) -> Self {
        Self {
            id: a.id.clone(),
            thread: a.session_id.clone(),
            kind: wire(&a.kind),
            summary: a.summary.clone(),
            command: a.command.clone(),
            cwd: a.cwd.clone(),
            reason: a.reason.clone(),
            files: a.files.clone(),
            received_at: a.received_at.into(),
        }
    }
}

/// An enum's wire spelling (`needs_human`), as the daemon writes it.
pub fn wire<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use senate_core::InvitedSeat;
    use senate_core::conference::{Signoff, SignoffRow};
    use std::time::Duration;

    #[test]
    fn conference_seats_expose_their_latest_signoff() {
        let now = Utc::now();
        let participant = Address::senator(&"delegate".parse().unwrap());
        let mut summary: ConferenceSummary = serde_json::from_value(serde_json::json!({
            "id": "conf-review",
            "topic": "Review",
            "convener": Address::senator(&"convener".parse().unwrap()),
            "state": "in_session",
            "seats": [],
            "floor": senate_core::FloorState::default(),
            "created_at": now,
        }))
        .unwrap();
        summary.seats = vec![
            InvitedSeat {
                target: "senate::chair".parse().unwrap(),
                committee: Some("senate".parse().unwrap()),
                status: SeatStatus::Seated {
                    participant: participant.clone(),
                    delegated_by: Some(Address::senator(&"chair-agent".parse().unwrap())),
                    ephemeral: true,
                },
                signoffs: vec![
                    Signoff {
                        stance: Stance::Concern,
                        by: participant.clone(),
                        updated_at: now - chrono::TimeDelta::seconds(1),
                        note: Some("Needs review".into()),
                    },
                    Signoff {
                        stance: Stance::Approve,
                        by: participant,
                        updated_at: now,
                        note: None,
                    },
                ],
            },
            InvitedSeat {
                target: "commons::chair".parse().unwrap(),
                committee: Some("commons".parse().unwrap()),
                status: SeatStatus::Pending,
                signoffs: vec![],
            },
        ];
        let view = conference_summary_view(&summary, Locale::En);
        assert_eq!(view.seats[0].signoff_status.as_deref(), Some("approve"));
        assert_eq!(view.seats[1].signoff_status, None);
        assert_eq!(
            view.seats[0].participant.as_deref(),
            Some("[senator::delegate]")
        );
        summary.signoffs = vec![
            SignoffRow {
                target: summary.seats[0].target.clone(),
                current: Some(summary.seats[0].signoffs[0].clone()),
                overdue: false,
            },
            SignoffRow {
                target: summary.seats[1].target.clone(),
                current: None,
                overdue: true,
            },
        ];
        let view = conference_summary_view(&summary, Locale::En);
        assert_eq!(view.seats[0].signoff_status.as_deref(), Some("concern"));
        assert_eq!(view.seats[1].signoff_status.as_deref(), Some("overdue"));
    }

    fn ts(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn prompt_session(id: &str, secs: u64) -> HostedSession {
        HostedSession {
            attention_tier: None,
            attention_since: None,
            display_name: id.to_string(),
            active: true,
            label: format!("payments::{id}"),
            session_id: id.to_string(),
            mention: format!("[senator::{id}]"),
            committee: Some("payments".to_string()),
            runtime: "claude".to_string(),
            model: None,
            dir: "/work".to_string(),
            running: true,
            started_at: None,
            attached: false,
            typed_secs_ago: None,
            prompt_tool: Some("Bash".to_string()),
            prompt_since: Some(ts(secs)),
            prompt_answerable: true,
            paused: false,
            host_warning: None,
        }
    }

    fn approval(id: &str, secs: u64) -> ApprovalRequest {
        ApprovalRequest {
            id: id.to_string(),
            thread: "codex-1".to_string(),
            kind: "command".to_string(),
            summary: format!("run {id}"),
            command: Some("cargo test".to_string()),
            cwd: Some("/work".to_string()),
            reason: None,
            files: Vec::new(),
            received_at: ts(secs),
        }
    }

    fn thread_item(
        committee: &str,
        root: u64,
        secs: u64,
        for_person: bool,
        to_decide: bool,
        agents: &[&str],
    ) -> InboxThread {
        InboxThread {
            committee: committee.to_string(),
            root,
            updated: root,
            title: format!("thread {committee}#{root}"),
            kind: if to_decide { "request" } else { "question" }.to_string(),
            kind_label: if to_decide { "request" } else { "question" }.to_string(),
            state: "suspended".to_string(),
            state_label: "suspended".to_string(),
            from: "[senator::claude]".to_string(),
            on_behalf_of: None,
            to: agents.iter().map(|a| format!("[senator::{a}]")).collect(),
            since: ts(secs),
            owner: None,
            triage: None,
            triage_label: None,
            reason: None,
            escalated_to: None,
            takeover: None,
            answered: false,
            for_person,
            asker: "[senator::claude]".to_string(),
            for_agents: agents.iter().map(|a| (*a).to_string()).collect(),
            escalated: to_decide,
            to_decide,
            unread: true,
            news_from: None,
            news_kind: None,
            news_kind_label: None,
            news_line: None,
            phase: None,
            artifacts: Vec::new(),
            next_owner: None,
            awaiting_acceptance: false,
            linked_downstream: None,
        }
    }

    fn docket(committee: &str, seq: u64, secs: u64) -> DocketSenate {
        DocketSenate {
            senate: "alice-desk".to_string(),
            title: "Senate alice-desk".to_string(),
            speaker: None,
            committees: vec![DocketCommittee {
                committee: committee.to_string(),
                items: vec![DocketEntry {
                    committee: committee.to_string(),
                    seq,
                    kind_label: "request".to_string(),
                    by: "[senator::auditor]".to_string(),
                    body: format!("docket {committee}#{seq}"),
                    awaiting: "addressed".to_string(),
                    why: "needs Speaker".to_string(),
                    agents: Vec::new(),
                    since: ts(secs),
                }],
                seats: Vec::new(),
            }],
        }
    }

    fn commission(committee: &str, root: u64, updated: u64, bucket: &str) -> CommissionThread {
        CommissionThread {
            committee: committee.to_string(),
            root,
            updated,
            title: format!("commission {committee}#{root}"),
            bucket: bucket.to_string(),
            bucket_label: bucket.to_string(),
            state: "active".to_string(),
            state_label: "active".to_string(),
            owner: None,
            summary_line: Some("status".to_string()),
            unread: bucket == "completed_unread",
            since: ts(100),
            origin_label: None,
            phase: None,
            artifacts: Vec::new(),
            next_owner: None,
            awaiting_acceptance: bucket == "pending_acceptance",
            linked_downstream: None,
        }
    }

    #[test]
    fn inbox_feed_orders_priorities_deduplicates_commissions_and_keeps_invariant_counts() {
        let sessions = vec![prompt_session("p2", 200), prompt_session("p1", 100)];
        let approvals = vec![approval("a2", 250), approval("a1", 150)];
        let inbox = vec![
            thread_item("payments", 10, 300, true, false, &["claude"]),
            thread_item("payments", 11, 180, true, true, &["codex"]),
            thread_item("payments", 12, 50, false, false, &["claude"]),
        ];
        let docket_list = vec![docket("payments", 40, 220)];
        let commissions = vec![
            // Overlaps with waiting thread payments#10 -> deduplicated in All, shown in Commissions filter.
            commission("payments", 10, 10, "pending_acceptance"),
            // Distinct actionable commission -> shown in both All and Commissions, counted in actionable_badge.
            commission("refund-v2", 25, 28, "completed_unread"),
            // Distinct in_progress commission -> shown in All and Commissions, excluded from actionable_badge.
            commission("docs", 30, 15, "in_progress"),
        ];

        let feed = build_inbox_feed(
            &sessions,
            &approvals,
            &inbox,
            &docket_list,
            &commissions,
            None,
            None,
        );

        let ids: Vec<&str> = feed.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "prompt:p1",
                "prompt:p2",
                "approval:a1",
                "approval:a2",
                "desk:payments:11",
                "docket:payments:40",
                "thread:payments:10",
                "commission:refund-v2:25",
                "commission:docs:30",
            ]
        );

        assert_eq!(feed.counts.approvals, 6);
        assert_eq!(feed.counts.threads, 1);
        assert_eq!(feed.counts.commissions, 3);
        assert_eq!(feed.counts.deduplicated_commissions, 2);
        assert_eq!(feed.counts.all, 9);
        assert_eq!(feed.counts.actionable_badge, 8);
        assert_eq!(feed.counts.working, 1);
        assert_eq!(
            feed.working.iter().map(|t| t.root).collect::<Vec<_>>(),
            vec![12]
        );

        // Filter projections keep counts invariant and Commissions view exposes all 3 commissions.
        assert_eq!(
            feed.filtered(InboxFilter::All).len(),
            feed.counts.all as usize
        );
        assert_eq!(
            feed.filtered(InboxFilter::Approvals).len(),
            feed.counts.approvals as usize
        );
        assert_eq!(
            feed.filtered(InboxFilter::Threads).len(),
            feed.counts.threads as usize
        );
        let comm_filtered = feed.filtered(InboxFilter::Commissions);
        assert_eq!(comm_filtered.len(), feed.counts.commissions as usize);
        assert_eq!(
            comm_filtered
                .iter()
                .map(|i| (i.id.as_str(), i.in_waiting))
                .collect::<Vec<_>>(),
            vec![
                ("commission:payments:10", true),
                ("commission:refund-v2:25", false),
                ("commission:docs:30", false),
            ]
        );
    }

    #[test]
    fn inbox_feed_applies_agent_and_search_filters_consistently() {
        let sessions = vec![prompt_session("lead", 100)];
        let approvals = vec![approval("a1", 150)];
        let inbox = vec![
            thread_item("payments", 10, 200, true, false, &["claude"]),
            thread_item("payments", 11, 210, true, false, &["codex"]),
            thread_item("payments", 12, 220, true, true, &["codex"]),
        ];
        let commissions = vec![
            commission("payments", 10, 10, "pending_acceptance"),
            commission("refund-v2", 25, 28, "completed_unread"),
        ];

        // Agent filter narrows non-escalated threads; escalated desk thread stays visible;
        // commissions deduplicate against the filtered waiting set.
        let by_codex = build_inbox_feed(
            &sessions,
            &approvals,
            &inbox,
            &[],
            &commissions,
            Some("codex"),
            None,
        );
        assert_eq!(by_codex.counts.threads, 1);
        assert_eq!(by_codex.counts.approvals, 3); // 1 prompt + 1 approval + 1 escalated desk thread
        assert_eq!(by_codex.counts.deduplicated_commissions, 2);

        // Search query filters across all categories uniformly.
        let by_query = build_inbox_feed(
            &sessions,
            &approvals,
            &inbox,
            &[],
            &commissions,
            None,
            Some("refund-v2"),
        );
        assert_eq!(
            by_query
                .items
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            vec!["commission:refund-v2:25"]
        );
        assert_eq!(by_query.counts.all, 1);
        assert_eq!(by_query.counts.commissions, 1);
    }
}
