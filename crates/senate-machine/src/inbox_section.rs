//! The four kinds of thing a person's inbox holds, each with the one action
//! it needs. `senate inbox`, the `senate watch` Inbox pane and the app's
//! Inbox all classify with this module, so an item lands in the same
//! section everywhere.
//!
//! | section | what it is | the person's action |
//! | --- | --- | --- |
//! | [`Authorization`](InboxSection::Authorization) | an escalation naming them, a request or decision put to them, an item on the Speaker's desk, an open proposal | authorize, refuse or decide |
//! | [`HostedPrompt`](InboxSection::HostedPrompt) | a hosted session stopped at a permission, trust or tool prompt | answer the prompt in that session |
//! | [`Acceptance`](InboxSection::Acceptance) | delivered work marked `awaiting_acceptance` whose acceptance is theirs | check it, then accept (archive) or follow up |
//! | [`Unread`](InboxSection::Unread) | an answer, note or status said to them that they have not seen | read it; nothing to decide |
//!
//! The classification reads only signals the log already carries (the
//! thread's state, its escalation, what was addressed to the person,
//! `awaiting_acceptance` and its owner, the root's execution
//! authorization) and a session's prompt state. It decides where an item
//! is listed and nothing else: listing, viewing or marking an item read
//! grants no authority and records nothing. Every grant still goes
//! through its own command and its own consent check at the point of
//! action.
//!
//! While the command chain is on, a question or a proposal goes up to the
//! person one level at a time. The server's own list
//! ([`InboxReply::pending`](crate::ipc::InboxReply::pending)) then says what has
//! come to them, also by an office they hold. The chair or an agent that is
//! Speaker still has the rest, and that agent has the whole desk.

use senate_core::{Address, Kind, Name, PendingReason, Seq, StatusState, ThreadSummary};
use serde::{Deserialize, Serialize};

/// Which section of the person's inbox an item belongs to, most pressing
/// first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxSection {
    /// Waits on the person to authorize, approve, refuse or decide.
    Authorization,
    /// A hosted session is blocked on an interactive prompt.
    HostedPrompt,
    /// Delivered work waits on the person's acceptance.
    Acceptance,
    /// Something said to the person that they have not read; no decision.
    Unread,
}

impl InboxSection {
    /// Every section, in the order inboxes list them.
    pub const ALL: [Self; 4] = [
        Self::Authorization,
        Self::HostedPrompt,
        Self::Acceptance,
        Self::Unread,
    ];

    /// The wire spelling (`authorization`, `hosted_prompt`, `acceptance`,
    /// `unread`).
    pub fn wire(self) -> &'static str {
        match self {
            Self::Authorization => "authorization",
            Self::HostedPrompt => "hosted_prompt",
            Self::Acceptance => "acceptance",
            Self::Unread => "unread",
        }
    }

    /// The section's heading.
    pub fn title(self, locale: senate_core::Locale) -> &'static str {
        match self {
            Self::Authorization => locale.pick("待你授权或决定", "Needs your authorization"),
            Self::HostedPrompt => locale.pick("托管会话在等提示", "Hosted sessions at a prompt"),
            Self::Acceptance => locale.pick("待你验收", "Delivered, awaiting your acceptance"),
            Self::Unread => locale.pick("未读更新", "Unread updates"),
        }
    }

    /// What the person does with an item in this section, in one line.
    pub fn action(self, locale: senate_core::Locale) -> &'static str {
        match self {
            Self::Authorization => locale.pick(
                "授权、拒绝或作出决定；你操作之前不会授予任何权限",
                "authorize, refuse or decide; nothing is granted until you act",
            ),
            Self::HostedPrompt => {
                locale.pick("在该会话里回答提示", "answer the prompt in that session")
            }
            Self::Acceptance => locale.pick(
                "检查交付的工作，然后验收（归档）或追问",
                "check the work, then accept (archive) it or follow up",
            ),
            Self::Unread => locale.pick("阅读即可，无需决定", "read it; no decision needed"),
        }
    }
}

/// Whether an escalation to `person` is in force on `t`. A summary written
/// before `escalation` was recorded says so with `suspended` and
/// `escalated_to` alone.
pub fn escalated_to(t: &ThreadSummary, person: &Name) -> bool {
    if t.state == StatusState::Archived {
        return false;
    }
    match &t.escalation {
        Some(e) => e.to == *person,
        None => t.state == StatusState::Suspended && t.escalated_to.as_ref() == Some(person),
    }
}

/// Whether `t` is a request the person can authorize or refuse with
/// `senate thread authorize`: a `request` root they did not sponsor that
/// carries no execution authorization yet.
pub fn authorizable_request(t: &ThreadSummary, person: &Name) -> bool {
    t.kind == Kind::Request && !t.is_authorized() && !t.is_sponsored_by(person)
}

/// Whether `t` waits on `person` for an authorization or a decision: an
/// escalation names them (a request the server parked on them for want of
/// an authorization is one), or the latest thing said to them in the
/// thread is a request or a decision they have not answered. Reading it
/// does not end this; only acting does.
pub fn asks_authorization(t: &ThreadSummary, person: &Name) -> bool {
    if t.state == StatusState::Archived {
        return false;
    }
    escalated_to(t, person)
        || t.directed_to(person)
            .is_some_and(|d| !d.escalated && matches!(d.kind, Kind::Request | Kind::Decision))
}

/// Whether `t`'s delivered work waits on `person`'s acceptance: marked
/// `awaiting_acceptance`, not archived, and its acceptance owner (the
/// explicit next owner, else its sponsor) is them.
pub fn awaits_acceptance_of(t: &ThreadSummary, person: &Name) -> bool {
    t.awaiting_acceptance
        && t.state != StatusState::Archived
        && t.acceptance_owner() == Address::senior(person)
}

/// Whether something addressed to `person` in `t` is newer than `seen`.
pub fn unread_for(t: &ThreadSummary, person: &Name, seen: Seq) -> bool {
    t.waits_on_person(person, seen)
        .is_some_and(|w| w.unread.is_some())
}

/// The section `t` is listed in for `person`, who has seen it up to
/// `seen`; `None` when it needs nothing of them. An item is in one
/// section only, the most pressing: a thread escalated to them that also
/// awaits their acceptance asks for their decision first.
pub fn thread_section(t: &ThreadSummary, person: &Name, seen: Seq) -> Option<InboxSection> {
    if t.state == StatusState::Archived {
        None
    } else if asks_authorization(t, person) {
        Some(InboxSection::Authorization)
    } else if awaits_acceptance_of(t, person) {
        Some(InboxSection::Acceptance)
    } else if unread_for(t, person, seen) {
        Some(InboxSection::Unread)
    } else {
        None
    }
}

/// The section of what the server lists as waiting for the person
/// ([`crate::ipc::InboxReply::pending`]). What only they can end is for them to
/// decide, whatever it is called there.
pub fn pending_section(reason: PendingReason) -> InboxSection {
    match reason {
        PendingReason::Acceptance => InboxSection::Acceptance,
        PendingReason::News => InboxSection::Unread,
        _ => InboxSection::Authorization,
    }
}

/// The section a hosted session's row is listed in: a prompt waiting in its
/// terminal; nothing once it is answered.
pub fn session_section(row: &crate::ipc::SessionRow) -> Option<InboxSection> {
    row.prompt.as_ref().map(|_| InboxSection::HostedPrompt)
}

#[cfg(test)]
pub(crate) mod tests;
